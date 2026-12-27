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
pub(crate) mod tests {
    use crate::chess;
    use rusqlite::params;

    #[test]
    fn pipeline_composition_uses_only_transaction_controls_and_owned_operations() {
        // The worker and migration tests prove the committed behavior. This
        // supplemental check detects bypasses that preserve identical SQL results.
        let (production, _) = include_str!("game_pipeline.rs")
            .split_once("#[cfg(test)]\npub(crate) mod tests")
            .expect("pipeline test module follows production composition");
        let compact: String = production
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        for (receiver, allowed) in [
            ("db.", &["transaction_with_behavior"][..]),
            ("tx.", &["commit", "total_changes"][..]),
        ] {
            for (index, _) in compact.match_indices(receiver) {
                let operation = compact[index + receiver.len()..]
                    .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
                    .next()
                    .unwrap();
                assert!(
                    allowed.contains(&operation),
                    "pipeline must call an owner for {receiver}{operation}"
                );
            }
        }
        let words = production
            .split(|character: char| !character.is_ascii_alphanumeric() && character != '_');
        for word in words {
            assert!(
                !matches!(
                    word,
                    "execute" | "execute_batch" | "prepare" | "prepare_cached" | "query"
                        | "query_map" | "query_row" | "params" | "named_params"
                ),
                "pipeline must call an owner for raw statement operation {word}"
            );
        }
    }

    #[test]
    fn archive_parent_retries_admitted_lane_and_waits_for_deferred_siblings() -> Result<()> {
        use crate::job_store::{Admission, NewJob, StartJob};
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::predecessor(&directory.path().join("archive-parent.sqlite3"), crate::db::TACTIC_DETECTOR_SCHEMA)?;
        let parent = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "archive".into(), operation: "scan".into() }),
            &Admission::Enabled,
        )?;
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, parent);
        start_scan(&mut db, parent, r#"{"v2":{"through":0,"after_ordinal":0}}"#)?;
        let feeder = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(feeder.operation, "compare_all");
        job_store::complete(&mut db, feeder.id, "archive", "", None)?;
        let lane = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(lane.operation, "capture_all");
        let sibling = job_store::next(&mut db, Some(&job_store::FailedTurn {
            job_id: lane.id, message: "retry this detector".into(),
        }), true)?.unwrap();
        assert_eq!(sibling.operation, "fork_all");
        assert_eq!(job_store::views(&db)?[0].status, "failed");
        job_store::retry(&mut db, parent)?;
        assert_eq!(job_store::views(&db)?[0].status, "running");
        assert!(job_store::next(&mut db, None, true)?.is_none());
        job_store::complete(&mut db, sibling.id, "archive", "", None)?;
        for operation in ["mate_all", "skewer_all", "pin_all", "discovery_all", "capture_all"] {
            assert_eq!(job_store::views(&db)?[0].status, "running");
            let sibling = job_store::next(&mut db, None, true)?.unwrap();
            assert_eq!(sibling.operation, operation);
            job_store::complete(&mut db, sibling.id, "archive", "", None)?;
        }
        let views = job_store::views(&db)?;
        assert_eq!((views[0].id, views[0].status.as_str()), (parent, "done"));
        Ok(())
    }

    #[test]
    fn failed_sealed_detector_preserves_retry_and_admits_siblings() -> Result<()> {
        use crate::game_payload_store::{self, Kind};
        use std::io::Read;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("failed-seal.sqlite3");
        let mut db = crate::db::Database::predecessor(&path, crate::db::TACTIC_DETECTOR_SCHEMA)?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status)
             VALUES ('pgn','Learner','upload','running')",
            [],
        )?;
        let import = db.last_insert_rowid();
        let pgn = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1\"]\n\n1. Ke2 1/2-1/2";
        let archived = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        let game = archived.game.id.clone();
        archive_upload(&mut db, &archived, import, pgn.len() as u64)?;
        job_store::complete(&mut db, import, "pgn", "Learner", None)?;
        let comparison = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(comparison.operation, "compare_new");
        job_store::complete(&mut db, comparison.id, "archive", "", None)?;

        let producer = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(producer.operation, "capture_new");
        let detector = producer.id;
        let deadline = || Instant::now() + std::time::Duration::from_secs(5);
        let bytes = prepare_tactics(
            &db, &game, Detector::Capture, scanner::CAPTURE_V1, deadline(),
        )?;
        assert!(!bytes.is_empty());
        let file = "retained";
        game_payload_store::reserve_output(&db, detector, file, &game, Kind::Detector, bytes.len())?;
        game_payload_store::append(&mut db, file, 0, &bytes)?;
        seal_detector(&mut db, detector, &game, file)?;
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, detector);
        let decode = |bytes: &[u8]| {
            serde_json::Deserializer::from_slice(bytes)
                .into_iter::<Observation>()
                .collect::<std::result::Result<_, _>>()
        };
        let mut batch = DetectorBatch {
            job: detector,
            detector: Detector::Capture,
            version: scanner::CAPTURE_V1,
            game: game.clone(),
            file: Some(file.into()),
            before: 0,
            after: bytes.len() as u64,
            findings: decode(&bytes)?,
            prefixes: Default::default(),
            finished: true,
            cursor: None,
        };
        db.execute_batch(
            "CREATE TEMP TRIGGER reject_sealed_capture BEFORE INSERT ON missed_captures
             BEGIN SELECT RAISE(ABORT, 'sealed capture fixture'); END;",
        )?;
        let error = apply_detector(&mut db, &batch).unwrap_err();
        assert!(error.to_string().contains("sealed capture fixture"));
        let failed = job_store::FailedTurn {
            job_id: detector, message: error.to_string(),
        };
        let select_sibling = |db: &mut Connection| {
            job_store::next(db, Some(&failed), true)?
                .ok_or_else(|| anyhow::anyhow!("sealed failure stopped a sibling detector"))
        };
        // Restore the old exclusive lease while the sealed retry stays failed.
        db.execute_batch(
            "CREATE TEMP TRIGGER keep_failed_seal_in_active_slot
             BEFORE UPDATE OF parked_detector ON main.game_output_lease
             BEGIN SELECT RAISE(IGNORE); END;",
        )?;
        assert_eq!(
            select_sibling(&mut db).err().unwrap().to_string(),
            "sealed failure stopped a sibling detector"
        );
        assert!(game_payload_store::output_held(&db, detector)?);
        assert!(!game_payload_store::output_parked(&db, detector)?);
        db.execute_batch("DROP TRIGGER keep_failed_seal_in_active_slot;")?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [detector])?;
        let sibling = select_sibling(&mut db)?;
        assert_eq!(sibling.operation, "fork_new");
        assert!(game_payload_store::output_parked(&db, detector)?);
        assert_eq!(game_payload_store::read_chunk(&db, file, 0)?, bytes);

        // A parked result never debits manual admission or creates a second producer.
        for (id, mib) in [("manual-a", 64), ("manual-b", 64), ("manual-c", 63)] {
            game_payload_store::reserve(&db, id, Kind::Pgn, mib * 1024 * 1024, i64::MAX)?;
        }
        assert!(game_payload_store::reserve(&db, "manual-extra", Kind::Pgn, 1, i64::MAX)
            .expect_err("manual staging quota").is::<game_payload_store::Unavailable>());
        assert!(!game_payload_store::output_available(&db, "detector")?);
        assert!(!game_payload_store::detector_recovery_available(&db, "capture")?);
        assert!(game_payload_store::detector_recovery_available(&db, "fork")?);
        assert_eq!(
            db.query_row("SELECT parked_files,parked_bytes,detector_files FROM game_payload_quota",
                [], |row| Ok((row.get::<_, usize>(0)?,row.get::<_, usize>(1)?,row.get::<_, usize>(2)?)))?,
            (1, bytes.len(), 0)
        );

        let another = pgn.replace("1. Ke2", "1. Kd2");
        let another = games::archive_game(chess::parse_pgn(&another, false, 1)?.remove(0)?, "Learner")?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status)
             VALUES ('pgn','Learner','upload','running')",
            [],
        )?;
        let another_import = db.last_insert_rowid();
        archive_upload(&mut db, &another, another_import, 10)?;
        job_store::complete(&mut db, another_import, "pgn", "Learner", None)?;
        assert_eq!(db.query_row("SELECT count(*) FROM games", [], |row| row.get::<_, usize>(0))?, 2);
        let comparison = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(comparison.operation, "compare_new");
        job_store::complete(&mut db, comparison.id, "archive", "", None)?;

        db.execute_batch("DROP TRIGGER reject_sealed_capture;")?;
        job_store::retry(&mut db, detector)?;
        drop(db);
        let mut db = crate::db::Database::open(&path)?;
        let (revision, sealed) = job_store::detector_checkpoint(&db, detector)?;
        assert_eq!(revision, batch.version);
        assert_eq!(sealed, Some((game, file.into())));
        let mut retry = Vec::new();
        game_payload_store::open(&db, file, deadline())?.read_to_end(&mut retry)?;
        assert_eq!(retry, bytes);
        batch.findings = decode(&retry)?;
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, detector);
        apply_detector(&mut db, &batch)?;
        assert!(apply_detector(&mut db, &batch).is_err());
        assert_eq!(db.query_row("SELECT count(*) FROM missed_captures", [], |row| row.get::<_, usize>(0))?, 1);
        assert!(game_payload_store::output_parked(&db, detector)?);
        assert!(crate::uploads::reclaim_payload(&mut db, &[], 0)?);
        assert!(!game_payload_store::output_held(&db, detector)?);
        assert_eq!(
            db.query_row("SELECT parked_files,parked_bytes FROM game_payload_quota",
                [], |row| Ok((row.get::<_, usize>(0)?,row.get::<_, usize>(1)?)))?,
            (0, 0)
        );
        Ok(())
    }

    #[test]
    fn schema_88_failed_detector_recovers_the_exact_remaining_sealed_bytes() -> Result<()> {
        use crate::{db::Database, game_payload_store::{self, Kind}};
        use std::io::{Read, Seek, SeekFrom};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained-seal.sqlite3");
        let mut db = Database::predecessor(&path, 88)?;
        let pgn = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1\"]\n\n1. Ke2 Kf7 2. Ke1 1/2-1/2";
        let candidate = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        let Acceptance::Added(game) = games::accept_game(&db, &candidate)? else {
            panic!("fixture game should be added")
        };
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status)
             VALUES ('archive','','capture_new','running')",
            [],
        )?;
        let job = db.last_insert_rowid();
        db.execute("INSERT INTO game_output_lease (job,kind) VALUES (?1,'detector')", [job])?;
        let deadline = || Instant::now() + std::time::Duration::from_secs(5);
        let bytes = prepare_tactics(
            &db, &game, Detector::Capture, scanner::CAPTURE_V1, deadline(),
        )?;
        let cut = 1 + bytes.iter().position(|byte| *byte == b'\n').unwrap();
        assert!(cut < bytes.len());
        let file = "v88-capture";
        game_payload_store::reserve_output(&db, job, file, &game, Kind::Detector, bytes.len())?;
        game_payload_store::append(&mut db, file, 0, &bytes)?;
        seal_detector(&mut db, job, &game, file)?;
        let Observation::Capture(first) = serde_json::from_slice(&bytes[..cut])? else {
            panic!("capture seal");
        };
        let tx = db.transaction()?;
        games::record_capture(&tx, &game, scanner::CAPTURE_V1, &first)?;
        tx.execute(
            "UPDATE jobs SET status='failed',error='retained failure',window_offset=?2,found=1 WHERE id=?1",
            params![job,cut],
        )?;
        tx.commit()?;
        drop(db);

        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(job_store::recover_running(&mut db)?, 0);
        assert!(game_payload_store::output_parked(&db, job)?);
        assert!(game_payload_store::output_available(&db, "detector")?);
        job_store::retry(&mut db, job)?;
        let resumed = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!((resumed.id, resumed.window_offset), (job, cut as u64));
        let (revision, seal) = job_store::detector_checkpoint(&db, job)?;
        assert_eq!(revision, scanner::CAPTURE_V1);
        assert_eq!(seal, Some((game.clone(), file.into())));
        let mut tail = Vec::new();
        let mut input = game_payload_store::open(&db, file, deadline())?;
        input.seek(SeekFrom::Start(resumed.window_offset))?;
        input.read_to_end(&mut tail)?;
        drop(input);
        assert_eq!(tail, &bytes[cut..]);
        let last = DetectorBatch {
            job,
            detector: Detector::Capture,
            version: revision,
            game,
            file: Some(file.into()),
            before: resumed.window_offset,
            after: bytes.len() as u64,
            findings: vec![serde_json::from_slice(&tail)?],
            prefixes: Default::default(),
            finished: true,
            cursor: None,
        };
        apply_detector(&mut db, &last)?;
        assert!(crate::uploads::reclaim_payload(&mut db, &[], 0)?);
        assert!(!game_payload_store::output_held(&db, job)?);
        assert_eq!(
            db.query_row("SELECT found FROM jobs WHERE id=?1", [job], |row| row.get::<_, usize>(0))?,
            2
        );
        Ok(())
    }

    use super::*;

    #[test]
    fn archive_upload_rolls_back_game_and_job_fanout_when_checkpoint_fails() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("archive.sqlite3"))?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','running')",
            [],
        )?;
        let job = db.last_insert_rowid();
        let text = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0";
        let game = games::archive_game(chess::parse_pgn(text, false, 1)?.remove(0)?, "Learner")?;
        let counts = |db: &Connection| -> Result<(u64, u64, u64, u64, u64, Option<String>)> {
            Ok(db.query_row(
                "SELECT (SELECT count(*) FROM games),
                        (SELECT count(*) FROM job_games),
                        (SELECT count(*) FROM jobs WHERE parent_id=?1),
                        added, existing, cursor FROM jobs WHERE id=?1",
                [job],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            )?)
        };
        db.execute_batch(
            "CREATE TRIGGER reject_upload_checkpoint BEFORE UPDATE OF cursor ON jobs
             WHEN NEW.operation='upload'
                  AND NEW.added=1
                  AND (SELECT count(*) FROM games)=1
                  AND (SELECT group_concat(operation, ',') FROM (
                      SELECT operation FROM jobs WHERE parent_id=NEW.id ORDER BY operation
                  ))='compare_new,mate_new,simple_tactics_new'
                  AND (SELECT count(*) FROM job_games)=4
             BEGIN SELECT RAISE(ABORT, 'checkpoint fixture'); END;",
        )?;
        let offset = text.len() as u64;
        assert!(archive_upload(&mut db, &game, job, offset)
            .unwrap_err()
            .to_string()
            .contains("checkpoint fixture"));
        assert_eq!(counts(&db)?, (0, 0, 0, 0, 0, None));

        db.execute_batch("DROP TRIGGER reject_upload_checkpoint;")?;
        archive_upload(&mut db, &game, job, offset)?;
        let accepted = (1, 4, 3, 1, 0, Some(offset.to_string()));
        assert_eq!(counts(&db)?, accepted);
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [job])?;
        archive_upload(&mut db, &game, job, offset)?;
        assert_eq!(counts(&db)?, accepted);
        Ok(())
    }

    #[test]
    fn retained_capture_reconstruction_preserves_the_original_finding() -> Result<()> {
        use crate::db::Database;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let db = Database::predecessor(&path, 46)?;
        let fen = "4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1";
        let pgn = format!(
            "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Opponent\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Ke2 1/2-1/2"
        );
        let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        let game_id = game.game.id.clone();
        assert!(matches!(games::accept_game(&db, &game)?, Acceptance::Added(id) if id == game_id));
        let position = chess::position_id(&chess::position(fen)?);
        db.execute(
            "INSERT INTO missed_captures(game_id,ply,position_id,played_move,captures,detector_version)
             VALUES (?1,0,?2,'e1f1','[\"a1a5\"]',1)",
            params![game_id, position],
        )?;
        drop(db);

        let error = Database::migrate_games(&path).expect_err("a changed archived move must prevent migration");
        assert!(error.to_string().contains("archived capture identity changed"));
        let db = Connection::open(&path)?;
        assert_eq!(Database::version(&db)?, 46);
        assert!(!db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='archived_capture_positions')",
            [],
            |row| row.get::<_, bool>(0),
        )?);
        db.execute("UPDATE missed_captures SET played_move='e1e2' WHERE game_id=?1", [&game_id])?;
        drop(db);

        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        let original: (String, String, String, i64, Option<String>) = db.query_row(
            "SELECT position_id,played_move,captures,detector_version,fen FROM missed_captures WHERE game_id=?1",
            [&game_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )?;
        assert_eq!(original, (position, "e1e2".into(), "[\"a1a5\"]".into(), 1, None));
        let work = crate::capture_publication::next(&db, 0)?.unwrap();
        assert_eq!(work.fen, fen);
        assert_eq!(work.game, game_id);
        Ok(())
    }

    pub(crate) fn run_mate_scan(db: &mut Connection, game: &str, scan: i64) -> Result<()> {
        let deadline = crate::capture_publication::test_support::test_deadline();
        let (version, _) = job_store::detector_checkpoint(db, scan)?;
        let bytes = prepare_tactics(db, game, Detector::Mate, version, deadline)?;
        run_fixture_scan(db, game, scan, Detector::Mate, version, &bytes)
    }

    pub(crate) fn run_capture_scan(db: &mut Connection, game: &str) -> Result<()> {
        let bytes = prepare_tactics(
            db,
            game,
            Detector::Capture,
            scanner::CAPTURE_V1,
            crate::capture_publication::test_support::test_deadline(),
        )?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','','capture_new','queued')",
            [],
        )?;
        let scan = db.last_insert_rowid();
        run_fixture_scan(db, game, scan, Detector::Capture, scanner::CAPTURE_V1, &bytes)?;
        db.execute("UPDATE jobs SET status='done' WHERE id=?1", [scan])?;
        Ok(())
    }

    fn run_fixture_scan(
        db: &mut Connection,
        game: &str,
        scan: i64,
        detector: Detector,
        version: i64,
        bytes: &[u8],
    ) -> Result<()> {
        let findings = serde_json::Deserializer::from_slice(bytes)
            .into_iter::<Observation>()
            .collect::<std::result::Result<Vec<_>, _>>()?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [scan])?;
        let file = (!findings.is_empty()).then(|| format!("mate-fixture-{scan}-{}", db.total_changes()));
        if let Some(file) = &file {
            crate::game_payload_store::stage_fixture(db, file, crate::game_payload_store::Kind::Detector, bytes)?;
            seal_detector(db, scan, game, file)?;
            db.execute("UPDATE jobs SET status='running' WHERE id=?1", [scan])?;
        }
        apply_detector(
            db,
            &DetectorBatch {
                job: scan,
                game: game.to_owned(),
                version,
                detector,
                file,
                before: 0,
                after: bytes.len() as u64,
                findings,
                finished: true,
                cursor: None,
                prefixes: Default::default(),
            },
        )
    }

    #[test]
    fn earlier_missed_mate_displaces_later_even_when_discovered_last() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&dir.path().join("reversed.sqlite3"))?;
        let pgn = "[White \"Learner\"]\n[Black \"Opponent\"]\n[SetUp \"1\"]\n[FEN \"4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1\"]\n\n1. Kc6 Kd8 2. Qf5 1/2-1/2";
        let archived = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        let Acceptance::Added(game) = games::accept_game(&db, &archived)? else {
            anyhow::bail!("expected new game");
        };
        let bytes = prepare_tactics(&db, &game, Detector::Mate, Detector::Mate.current_version(),
            crate::capture_publication::test_support::test_deadline())?;
        let observations = serde_json::Deserializer::from_slice(&bytes)
            .into_iter::<Observation>().collect::<std::result::Result<Vec<_>, _>>()?;
        let [Observation::Mate(earlier), Observation::Mate(later)] = observations.as_slice() else {
            anyhow::bail!("expected two mate misses");
        };
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let probes = Arc::new(AtomicUsize::new(0));
        let observed = probes.clone();
        db.flush_prepared_statement_cache();
        db.authorizer(Some(move |context: AuthContext<'_>| {
            if let AuthAction::Read { table_name: "game_mate_findings", column_name: "outcome", .. } = context.action {
                observed.fetch_add(1, Ordering::Relaxed);
            }
            Authorization::Allow
        }));
        let tx = db.transaction()?;
        assert_eq!(game_mates::publish_shared(&tx, &game, later)?, 1);
        assert!(crate::game_puzzles::has_mate_occurrence(&tx, &game, later.ply)?);
        tx.commit()?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(probes.load(Ordering::Relaxed), 1, "one prior-miss lookup per published mate");
        // A retained collection winner can predate the Games finding ledger.
        // Exercise both delivery directions, then roll back to the normal ledger.
        let tx = db.transaction()?;
        tx.execute("DELETE FROM game_mate_findings WHERE game_id=?1", [&game])?;
        assert_eq!(game_mates::publish_shared(&tx, &game, earlier)?, 1);
        assert!(crate::game_puzzles::has_mate_occurrence(&tx, &game, earlier.ply)?);
        tx.execute("DELETE FROM game_mate_findings WHERE game_id=?1", [&game])?;
        assert_eq!(game_mates::publish_shared(&tx, &game, later)?, 1);
        assert!(!crate::game_puzzles::has_mate_occurrence(&tx, &game, later.ply)?);
        assert_eq!(tx.query_row("SELECT outcome FROM game_mate_findings WHERE game_id=?1 AND ply=?2",
            params![game, later.ply], |row| row.get::<_,String>(0))?, "covered");
        tx.rollback()?;
        // Losing an eligible occurrence and replacing it is one indivisible change.
        let tx = db.transaction()?;
        assert_eq!(game_mates::publish_shared(&tx, &game, earlier)?, 1);
        tx.rollback()?;
        assert!(crate::game_puzzles::has_mate_occurrence(&db, &game, later.ply)?);
        let tx = db.transaction()?;
        assert_eq!(game_mates::publish_shared(&tx, &game, earlier)?, 1);
        let writes = tx.total_changes();
        assert_eq!(game_mates::publish_shared(&tx, &game, later)?, 0);
        assert_eq!(tx.total_changes(), writes);
        assert!(crate::game_puzzles::has_mate_occurrence(&tx, &game, earlier.ply)?);
        assert!(!crate::game_puzzles::has_mate_occurrence(&tx, &game, later.ply)?);
        assert_eq!(tx.query_row("SELECT count(*) FROM missed_game_tactics WHERE game_id=?1 AND mate=1",
            [&game], |r| r.get::<_, i64>(0))?, 2);
        assert_eq!(tx.query_row("SELECT count(*) FROM game_review_exercise WHERE game=?1 AND puzzle IS NOT NULL",
            [&game], |r| r.get::<_, i64>(0))?, 1);
        assert_eq!(tx.query_row("SELECT game_ply FROM tactics WHERE game_id=?1 AND retired=0",
            [&game], |r| r.get::<_, usize>(0))?, earlier.ply);
        assert!(tx.query_row("SELECT retired FROM tactics WHERE game_id=?1 AND game_ply=?2",
            params![game, later.ply], |r| r.get::<_, bool>(0))?);
        // The same position is now a first miss in another game. Reuse its identity.
        games::test_puzzle_game(&tx, "another-game", None)?;
        assert_eq!(game_mates::publish_shared(&tx, "another-game", later)?, 1);
        assert!(crate::game_puzzles::has_mate_occurrence(&tx, "another-game", later.ply)?);
        assert!(!tx.query_row("SELECT retired FROM tactics WHERE game_id=?1 AND game_ply=?2",
            params![game, later.ply], |r| r.get::<_, bool>(0))?);
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn mates_from_real_import_deduplicate_and_issue_every_shortest_branch() -> Result<()> {
        use crate::{db::Database, full_line::Move, full_line_store, review, study_store};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::init(&path)?;
        let start = "4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1";
        let finish = "3k4/8/3K4/5Q2/8/8/8/8 w - - 2 2";
        let import = |db: &mut Connection, fen, moves| -> Result<(String, i64)> {
            db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','running')", [])?;
            let parent = db.last_insert_rowid();
            let day = crate::daily_store::day_at(chrono::Utc::now().timestamp())?;
            let pgn = format!(
                "[White \"Learner\"]\n[Date \"{day}\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n{moves} 1/2-1/2"
            );
            let game =
                games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            archive_upload(db, &game, parent, 50)?;
            let scan = stage(db, parent, "mate_new")?;
            run_mate_scan(db, &game.game.id, scan)?;
            Ok((game.game.id, scan))
        };
        let (miss, scan) = import(&mut db, start, "1. Kc6 Kd8 2. Qf5")?;
        let outcome = |db: &Connection, game: &str, ply| -> Result<(String, i64)> {
            Ok(db.query_row(
                "SELECT outcome,distance FROM game_mate_findings WHERE game_id=?1 AND ply=?2",
                params![game, ply],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        };
        assert_eq!(outcome(&db, &miss, 0)?, ("published".into(), 2));
        assert_eq!(outcome(&db, &miss, 2)?, ("covered".into(), 1));
        assert!(crate::game_puzzles::has_mate_occurrence(&db, &miss, 0)?);
        assert!(!crate::game_puzzles::has_mate_occurrence(&db, &miss, 2)?);
        assert_eq!(db.query_row("SELECT count(*) FROM missed_game_tactics WHERE game_id=?1 AND mate=1",
            [&miss], |r| r.get::<_, i64>(0))?, 2);
        run_mate_scan(&mut db, &miss, scan)?;
        let card: String = db.query_row(
            "SELECT card FROM game_mate_cards WHERE distance=2",
            [],
            |row| row.get(0),
        )?;
        while !crate::queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        // Keep the issuing and grading consumer independent of the game jobs and history.
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let deny_game_work = |context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name:
                    "jobs" | "games" | "game_mate_findings" | "game_mate_audit" | "game_mate_cards",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        };
        db.flush_prepared_statement_cache();
        db.authorizer(Some(deny_game_work));
        let issued = review::next(
            &mut db,
            crate::study::Next {
                after: None,
                dataset: None,
            },
        )?
        .expect("prepared game mate");
        assert_eq!(issued.fen, start);
        let attempt = study_store::state(&db)?.unwrap();
        let play = full_line_store::for_review(&db, attempt)?.unwrap();
        let dataset = crate::db::dataset(&db)?;
        let command = |step, played: &str| Move {
            dataset: dataset.clone(),
            play,
            step,
            played: Some(played.to_owned()),
        };
        let answer = |db: &mut Connection, step, played| {
            review::move_full_line(db, command(step, played), review::FullLineSurface::Study)
        };
        let setup = answer(&mut db, 0, "c5f5")?.view;
        assert_eq!(setup.step, 2);
        assert!(setup.result.is_none() && setup.solution.is_none() && setup.payoff.is_none());
        assert_eq!(setup.last_move.as_deref(), Some("e8d8"));
        let learned: i64 = db.query_row(
            "SELECT count(*) FROM learning WHERE card_id=?1",
            [&card],
            |r| r.get(0),
        )?;
        assert_eq!(learned, 0);
        drop(db);
        let mut db = Database::init(&path)?;
        db.authorizer(Some(deny_game_work));
        // Noncanonical but equally fast final mate for the chosen setup.
        let solved = answer(&mut db, 2, "f5f8")?.view;
        assert_eq!(solved.result.unwrap().rating.label(), "Good");
        assert_eq!(solved.solution.unwrap().moves, ["c5f5", "e8d8", "f5f8"]);
        let before = db.total_changes();
        assert_eq!(answer(&mut db, 2, "f5f8")?.view.step, 3);
        assert_eq!(db.total_changes(), before);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let (played, _) = import(&mut db, start, "1. Qf5 Kd8 2. Qe6")?;
        let (repeat, _) = import(&mut db, finish, "2. Qf6+")?;
        assert_eq!(outcome(&db, &played, 0)?, ("played".into(), 2));
        assert!(!crate::game_puzzles::has_mate_occurrence(&db, &played, 0)?);
        assert!(crate::game_puzzles::has_mate_occurrence(&db, &played, 2)?);
        assert_eq!(outcome(&db, &played, 2)?, ("published".into(), 1));
        assert_eq!(outcome(&db, &repeat, 0)?, ("duplicate".into(), 1));
        assert_eq!(
            db.query_row("SELECT count(*) FROM game_mate_cards", [], |row| row
                .get::<_, usize>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn retained_unknown_assignment_reopens_the_same_child_after_date_enrichment() -> Result<()> {
        use crate::db::Database;
        let folder=tempfile::tempdir()?;
        let path=folder.path().join("same-parent");
        let mut db=Database::predecessor(&path,109)?;
        db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES('pgn','Learner','upload','running')",[])?;
        let parent=db.last_insert_rowid();
        let candidate=|day:&str| games::archive_game(chess::parse_pgn(&format!("[White \"Learner\"]\n[Black \"Opponent\"]\n[Date \"{day}\"]\n\n1. e4 e5 1-0"),false,1)?.remove(0)?,"Learner");
        let old=candidate("????.??.??")?;
        archive_upload(&mut db,&old,parent,60)?;
        let game: String=db.query_row("SELECT game_id FROM job_games WHERE job_id=?1",[parent],|r|r.get(0))?;
        let child:i64=db.query_row("SELECT id FROM jobs WHERE parent_id=?1 AND operation='mate_new'",[parent],|r|r.get(0))?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db=Database::init(&path)?;
        assert!(job_store::pending_tactic_game(&db,child)?.is_none());
        db.execute("UPDATE jobs SET status='running' WHERE id=?1",[child])?;
        job_store::complete(&mut db,child,"archive","",None)?;
        assert_eq!(db.execute("INSERT OR IGNORE INTO job_games(job_id,game_id) VALUES(?1,?2)",rusqlite::params![child,game])?,0);
        db.execute("UPDATE jobs SET status='running' WHERE id=?1",[parent])?;
        archive_upload(&mut db,&candidate("2026.09.01")?,parent,120)?;
        assert_eq!(db.query_row("SELECT status,deferred_intake FROM jobs WHERE id=?1",[child],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?)))?,("queued".into(),Some("detector".into())));
        assert_eq!(job_store::pending_tactic_game(&db,child)?.as_deref(),Some(game.as_str()));
        assert_eq!(db.query_row("SELECT count(*) FROM jobs WHERE parent_id=?1 AND operation='mate_new'",[parent],|r|r.get::<_,u64>(0))?,1);
        let material: i64 = db.query_row(
            "SELECT id FROM jobs WHERE parent_id=?1 AND operation='simple_tactics_new'",
            [parent], |r| r.get(0),
        )?;
        // A corrected date reopens mate work only. Running the stale assignment
        // repair must never reactivate the retired material child.
        assert!(job_store::pending_tactic_game(&db, material)?.is_none());
        while crate::game_tactics_cutoff::pending(&db)? {
            let tx = db.transaction()?;
            advance_assignments(&tx)?;
            tx.commit()?;
        }
        assert!(job_store::pending_tactic_game(&db, material)?.is_none());
        Ok(())
    }

    #[test]
    fn retained_mate_recovery_skips_excluded_proofs_and_advances_their_exact_address() -> Result<()> {
        use anyhow::Context;
        use crate::db::Database;
        use rusqlite::hooks::{AuthAction,AuthContext,Authorization};
        let folder=tempfile::tempdir()?;
        let mut db=Database::init(&folder.path().join("mate-scope"))?;
        for ordinal in 0..4 {
            let game=format!("!old{ordinal}");
            games::test_puzzle_game(&db,&game,Some("2026.08.31"))?;
            db.execute("INSERT INTO game_tactic_cutoff_exclusions VALUES(?1)",[&game])?;
            db.execute("INSERT INTO game_mate_findings(game_id,ply,position_id,distance,outcome) VALUES(?1,0,'old-proof',2,'published')",[&game])?;
        }
        let fen="4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1";
        let pgn=format!("[White \"Learner\"]\n[Black \"Opponent\"]\n[Date \"2026.09.01\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kc6 Kd8 2. Qf5 1/2-1/2");
        let candidate=games::archive_game(chess::parse_pgn(&pgn,false,1)?.remove(0)?,"Learner")?;
        let Acceptance::Added(game)=games::accept_game(&db,&candidate)? else {panic!("fixture");};
        let bytes=prepare_tactics(&db,&game,Detector::Mate,Detector::Mate.current_version(),Instant::now()+std::time::Duration::from_secs(5))?;
        let finding=serde_json::Deserializer::from_slice(&bytes).into_iter::<Observation>().filter_map(|r|match r.ok()?{Observation::Mate(m) if m.ply==0=>Some(m),_=>None}).next().context("eligible mate fixture")?;
        db.execute("INSERT INTO game_mate_findings(game_id,ply,position_id,distance,outcome) VALUES(?1,0,?2,?3,'published')",rusqlite::params![game,finding.position,finding.proof.distance])?;
        db.execute("INSERT INTO jobs(provider,username,operation,status,payload) VALUES('archive','','mate_review_recovery','running',?1)",[serde_json::to_string(&(game.clone(),0))?])?;
        let job=db.last_insert_rowid();
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context:AuthContext<'_>|match context.action{AuthAction::Read{table_name:"games",column_name:"game_ir",..}=>Authorization::Deny,_=>Authorization::Allow}));
        assert!(games::book_game(&db,"!old0").is_err());
        let page=prepare_mate_review_recovery(&db,job,Instant::now()+std::time::Duration::from_secs(5))?;
        assert!(page.findings.is_empty());
        let tx=db.transaction()?;page.apply(&tx,job)?;tx.commit()?;
        db.authorizer(None::<fn(AuthContext<'_>)->Authorization>);
        assert_eq!(db.query_row("SELECT status,cursor FROM jobs WHERE id=?1",[job],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?,("queued".into(),serde_json::to_string(&("!old3",0))?));
        db.execute("UPDATE jobs SET status='running' WHERE id=?1",[job])?;
        let page=prepare_mate_review_recovery(&db,job,Instant::now()+std::time::Duration::from_secs(5))?;
        assert_eq!(page.findings.len(),1);
        db.execute("UPDATE game_tactic_cutoff_revision SET revision=revision+1",[])?;
        let tx=db.transaction()?;assert!(page.apply(&tx,job).unwrap_err().is::<crate::writer::Unavailable>());tx.rollback()?;
        let page=prepare_mate_review_recovery(&db,job,Instant::now()+std::time::Duration::from_secs(5))?;
        let tx=db.transaction()?;page.apply(&tx,job)?;tx.commit()?;
        assert_eq!(db.query_row("SELECT count(*) FROM missed_game_tactics WHERE game_id=?1",[game],|r|r.get::<_,u64>(0))?,1);
        assert_eq!(db.query_row("SELECT count(*) FROM game_mate_findings WHERE game_id LIKE '!old%'",[],|r|r.get::<_,u64>(0))?,4);
        Ok(())
    }

    #[test]
    fn excluded_sealed_mate_archives_observations_without_changing_published_material() -> Result<()> {
        use crate::{db::Database, game_payload_store::{self,Kind}};
        use rusqlite::hooks::{AuthAction,AuthContext,Authorization};
        let folder=tempfile::tempdir()?;
        let path=folder.path().join("retired-mate");
        let mut db=Database::predecessor(&path,109)?;
        let fen="4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1";
        let pgn=format!("[White \"Learner\"]\n[Date \"2026.08.31\"]\n[Black \"Opponent\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kc6 Kd8 2. Qf5 1/2-1/2");
        let candidate=games::archive_game(chess::parse_pgn(&pgn,false,1)?.remove(0)?,"Learner")?;
        let Acceptance::Added(game)=games::accept_game(&db,&candidate)? else { panic!("fixture game"); };
        let answer="d6e6";
        let plan=catalog::prepare_tactic(catalog::TacticInput{name:"Earlier material",route:&chess::Route{fen:fen.into(),moves:vec![answer.into()]},answers:&[answer.into()],source:Some((&game,0,"d6c6"))})?;
        let card=catalog::apply_tactic(&db,&plan)?;
        db.execute("UPDATE tactics SET game_discovery=1 WHERE id=?1",[&card])?;
        let prior=|db:&Connection| db.query_row("SELECT t.name,t.route,t.retired,c.answers,c.retired FROM tactics t JOIN cards c ON c.id=t.id WHERE t.id=?1",[&card],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,bool>(2)?,r.get::<_,String>(3)?,r.get::<_,bool>(4)?)));
        let saved=prior(&db)?;
        let revision=Detector::Mate.current_version();
        let bytes=prepare_tactics(&db,&game,Detector::Mate,revision,Instant::now()+std::time::Duration::from_secs(5))?;
        let findings=serde_json::Deserializer::from_slice(&bytes).into_iter::<Observation>().collect::<std::result::Result<Vec<_>,_>>()?;
        assert!(findings.iter().any(|finding| matches!(finding,Observation::Mate(m) if m.ply==0)));
        db.execute("INSERT INTO jobs(provider,username,operation,status,tactic_detector,detector_version) VALUES ('archive','','mate_new','running','mate',?1)",[revision])?;
        let job=db.last_insert_rowid();
        db.execute("INSERT INTO job_games(job_id,game_id) VALUES (?1,?2)",rusqlite::params![job,game])?;
        let file="sealed-retired-mate";
        game_payload_store::stage_fixture(&mut db,file,Kind::Detector,&bytes)?;
        seal_detector(&mut db,job,&game,file)?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db=Database::init(&path)?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1",[job])?;
        let batch=DetectorBatch{job,detector:Detector::Mate,version:revision,game:game.clone(),file:Some(file.into()),before:0,after:bytes.len() as u64,findings,finished:true,cursor:None,prefixes:Default::default()};
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context:AuthContext<'_>| match context.action {
            AuthAction::Read{table_name:"tactics"|"cards"|"learning",..} | AuthAction::Update{table_name:"tactics"|"cards"|"learning",..} => Authorization::Deny,
            _=>Authorization::Allow,
        }));
        // Former publication path crosses this boundary for the same address.
        let tx=db.transaction()?;
        let mate=batch.findings.iter().find_map(|finding|match finding {Observation::Mate(m) if m.ply==0=>Some(m),_=>None}).unwrap();
        assert!(game_mates::publish_shared(&tx,&game,mate).is_err());
        tx.rollback()?;
        let tx = db.transaction_with_behavior(Immediate)?;
        apply_detector_in(&tx, &batch, &MaterialAudits::new())?;
        tx.commit()?;
        db.authorizer(None::<fn(AuthContext<'_>)->Authorization>);
        assert_eq!(prior(&db)?,saved);
        assert_eq!(db.query_row("SELECT count(*) FROM game_mate_findings WHERE game_id=?1",[&game],|r|r.get::<_,u64>(0))?,0);
        let archived:String=db.query_row("SELECT observations FROM game_tactic_cutoff_retired_seals WHERE job=?1 AND payload=?2 AND before_offset=0",rusqlite::params![job,file],|r|r.get(0))?;
        assert_eq!(serde_json::from_str::<serde_json::Value>(&archived)?,serde_json::to_value(&batch.findings)?);
        let tx = db.transaction_with_behavior(Immediate)?;
        assert!(apply_detector_in(&tx, &batch, &MaterialAudits::new()).is_err());
        tx.rollback()?;
        assert_eq!(prior(&db)?,saved);
        Ok(())
    }

    #[test]
    fn retained_single_answer_stays_pinned_when_its_game_card_becomes_mate_in_two() -> Result<()> {
        use crate::{
            db::Database,
            review,
            study::{AnswerAction, AnswerIntentV1, Next},
            study_store,
        };
        for issue_before_migration in [false, true] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("db");
            let mut db = Database::predecessor(&path, 62)?;
            let fen = "4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1";
            let old_answer = "d6e6";
            let pgn = format!(
                "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. Kc6 Kd8 2. Qf5 1/2-1/2"
            );
            let game =
                games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            games::accept_game(&db, &game)?;
            let game = game.game.id;
            let plan = catalog::prepare_tactic(catalog::TacticInput {
                name: "Earlier material",
                route: &chess::Route {
                    fen: fen.into(),
                    moves: vec![old_answer.into()],
                },
                answers: &[old_answer.into()],
                source: Some((&game, 0, "d6c6")),
            })?;
            let card = catalog::apply_tactic(&db, &plan)?;
            let prior_content: (String, String, String) = db.query_row(
            "SELECT t.name,t.route,c.answers FROM tactics t JOIN cards c ON t.id=c.id WHERE t.id=?1",
            [&card], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
            let issued = if issue_before_migration {
                Database::add_legacy_tactic_order_fixture(&db)?;
                while !crate::queue_store::seed_batch(&mut db)? {}
                crate::daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
                let issued = review::next(
                    &mut db,
                    Next {
                        after: None,
                        dataset: None,
                    },
                )?
                .unwrap();
                assert!(matches!(
                    issued.activity,
                    crate::study::Activity::SingleAnswer { .. }
                ));
                Database::remove_legacy_tactic_order_fixture(&db)?;
                Some(issued)
            } else {
                None
            };
            drop(db);

            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            assert!(catalog::tactics(&db, "")?.is_empty());
            assert_eq!(
                study_store::current(&db)?.map(|view| view.attempt),
                issued.as_ref().map(|view| view.attempt)
            );
            let scan = db.query_row(
                "SELECT id FROM jobs WHERE operation='mate_audit'",
                [],
                |row| row.get(0),
            )?;
            run_mate_scan(&mut db, &game, scan)?;
            let next_version: String = db.query_row(
                "SELECT version FROM lichess_cards WHERE card=?1",
                [&card],
                |row| row.get(0),
            )?;
            assert_eq!(next_version, "short-mate-1");
            let prior_version = crate::card_revision::tactic_version(None, &prior_content.2);
            let archived: (String, String, String) = db.query_row(
            "SELECT name,route,answers FROM archived_game_tactic_content WHERE card=?1 AND version=?2",
            params![card, prior_version], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
            assert_eq!(archived, prior_content);
            if !issue_before_migration {
                assert!(study_store::current(&db)?.is_none());
                continue;
            }
            let retained = study_store::current(&db)?.unwrap();
            assert!(matches!(
                retained.activity,
                crate::study::Activity::SingleAnswer { .. }
            ));
            let command = || AnswerIntentV1 {
                attempt: retained.attempt,
                dataset: retained.dataset.clone(),
                action: AnswerAction::Play(old_answer.into()),
            };
            let accepted = serde_json::to_value(review::answer(&mut db, command())?)?;
            assert_eq!(accepted["rating"], "Good");
            assert_eq!(accepted["answers"], serde_json::json!([old_answer]));
            let before = db.total_changes();
            assert_eq!(
                serde_json::to_value(review::answer(&mut db, command())?)?,
                accepted
            );
            assert_eq!(db.total_changes(), before);
        }
        Ok(())
    }

    fn fork_batch(db: &mut Connection, game: &str, parent: i64, archive: bool) -> Result<DetectorBatch> {
        use crate::capture_publication::test_support::test_deadline;
        let scan = stage(
            db,
            parent,
            job_store::scan_operation(Detector::Fork, archive),
        )?;
        let bytes = prepare_tactics(
            db,
            game,
            Detector::Fork,
            1,
            test_deadline(),
        )?;
        let findings = serde_json::Deserializer::from_slice(&bytes)
            .into_iter::<Observation>()
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert!(matches!(findings.as_slice(), [Observation::Fork { .. }]));
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [scan])?;
        let file = format!("fork-fixture-{scan}");
        crate::game_payload_store::stage_fixture(db, &file, crate::game_payload_store::Kind::Detector, &bytes)?;
        seal_detector(db, scan, game, &file)?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [scan])?;
        Ok(DetectorBatch {
            job: scan,
            game: game.to_owned(),
            version: Detector::Fork.current_version(),
            detector: Detector::Fork,
            file: Some(file),
            before: 0,
            after: bytes.len() as u64,
            findings,
            finished: true,
            cursor: archive.then(|| "advanced".into()),
            prefixes: Default::default(),
        })
    }

    fn scan_forks(db: &mut Connection, game: &str, parent: i64, archive: bool) -> Result<()> {
        let batch = fork_batch(db, game, parent, archive)?;
        apply_detector(db, &batch)
    }

    #[test]
    fn a_substituted_detector_uses_the_same_seal_and_material_intake() -> Result<()> {
        use crate::chess::line_tactics::{Family, Kind, Root};

        const FEN: &str = "4q3/8/8/4k3/8/8/8/R6K w - - 0 1";
        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("detector.sqlite3"))?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','done')",
            [],
        )?;
        let pgn = format!("[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"{FEN}\"]\n\n1. Ra2 1/2-1/2");
        let saved = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        archive_upload(&mut db, &saved, 1, 50)?;
        let address = &saved.game.id;
        let detector = Detector::Line(Family::Skewer);
        let deadline = || Instant::now() + std::time::Duration::from_secs(5);
        let empty: TacticProgram = |_, _, _| Ok(());
        assert!(collect_tactics(&db, address, detector, empty, deadline())?.is_empty());
        let alternate: TacticProgram = |decisions, _, emit| {
            let decision = &decisions[0];
            emit(Observation::Material(scanner::LineFinding {
                ply: decision.ply,
                position: decision.position.clone(),
                fen: FEN.into(),
                played: "a1a2".into(),
                roots: vec![Root { movement: "a1e1".into(), kind: Kind::Skewer }],
            }))
        };
        let output = collect_tactics(&db, address, detector, alternate, deadline())?;
        let job = stage(&db, 1, job_store::scan_operation(detector, false))?;
        run_fixture_scan(&mut db, address, job, detector, detector.current_version(), &output)?;
        let work = capture_publication::next(&db, 0)?.expect("saved detector finding");
        assert_eq!(work.game, *address);
        assert_eq!(work.fen, FEN);
        assert!(matches!(work.kind, crate::tactic_worker_protocol::FindingKind::Line(_)));
        Ok(())
    }

    #[test]
    fn sealed_fork_resumes_with_its_saved_revision() -> Result<()> {
        use std::io::Read;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("sealed-fork.sqlite3");
        let mut db = crate::db::Database::init(&path)?;
        db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','done')", [])?;
        let pgn = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"8/p7/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1\"]\n\n1. Nc7 1/2-1/2";
        let saved = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        archive_upload(&mut db, &saved, 1, 50)?;
        let mut batch = fork_batch(&mut db, &saved.game.id, 1, false)?;
        // A deployed revision can differ from the existing job and its seal.
        db.execute("UPDATE jobs SET detector_version=1 WHERE id=?1", [batch.job])?;
        drop(db);

        let mut db = crate::db::Database::open(&path)?;
        let (version, seal) = job_store::detector_checkpoint(&db, batch.job)?;
        let (game, file) = seal.expect("retained seal");
        assert_eq!(version, 1);
        assert_eq!(game, batch.game);
        let mut bytes = Vec::new();
        crate::game_payload_store::open(&db, &file, Instant::now() + std::time::Duration::from_secs(5))?
            .read_to_end(&mut bytes)?;
        batch.findings = serde_json::Deserializer::from_slice(&bytes)
            .into_iter::<Observation>()
            .collect::<std::result::Result<_, _>>()?;
        batch.version = version;
        let admissions = apply_prepared_detector(&mut db, &batch, &MaterialAudits::new())?;
        assert_eq!(admissions.findings, 1);
        assert_eq!(admissions.searches, 0);
        let after = db.total_changes();
        assert!(apply_prepared_detector(&mut db, &batch, &MaterialAudits::new()).is_err());
        assert_eq!(db.total_changes(), after);
        assert_eq!(db.query_row("SELECT detector_version FROM fork_findings", [], |row| row.get::<_, i64>(0))?, version);
        Ok(())
    }

    #[test]
    fn a_better_knight_capture_excludes_the_pawn_fork_and_stays_in_replay() -> Result<()> {
        use crate::{
            capture_publication::{
                self,
                test_support::{fixture_evidence, test_deadline},
            },
            db::Database,
            tactic_worker_protocol::FindingKind,
        };
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("db");
        let mut db = Database::init(&path)?;
        db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','done')", [])?;
        let pgn = r#"[White "Learner"]
[Date "2026.12.01"]
[Black "Opponent"]
[Result "1/2-1/2"]
[SetUp "1"]
[FEN "8/ppK2k2/5pb1/5n2/6P1/2P5/PP1B4/4R3 w - - 5 31"]

31. Kxb7 1/2-1/2"#;
        let saved = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        archive_upload(&mut db, &saved, 1, 50)?;
        scan_forks(&mut db, &saved.game.id, 1, false)?;
        let dataset = crate::db::dataset(&db)?;
        let forks = |db: &mut Connection| -> Result<serde_json::Value> {
            Ok(serde_json::to_value(games::fork_review::browse(
                db,
                serde_json::from_value(serde_json::json!({"dataset": dataset}))?,
            )?)?)
        };
        let hints = |db: &mut Connection| -> Result<serde_json::Value> {
            Ok(serde_json::to_value(games::better_captures::read(
                db,
                saved.game.id.clone(),
                serde_json::from_value(serde_json::json!({"dataset": dataset}))?,
            )?)?)
        };
        let work = capture_publication::next(&db, 0)?.unwrap();
        assert_eq!(work.kind, FindingKind::Fork);
        assert_eq!(forks(&mut db)?["rows"], serde_json::json!([]));
        assert_eq!(hints(&mut db)?["moves"], serde_json::json!([]));
        let before = db.total_changes();
        assert!(
            capture_publication::submit(
                &mut db,
                &work,
                &crate::tactic_qualification::Evidence::Terminal,
                test_deadline(),
            )
            .is_err()
        );
        assert_eq!(db.total_changes(), before);

        let evidence = fixture_evidence(&work, "g4f5")?;
        db.execute_batch(
            "CREATE TEMP TRIGGER reject_review_fact BEFORE INSERT ON game_better_captures
             BEGIN SELECT RAISE(ABORT, 'simulated projection failure'); END;",
        )?;
        assert!(capture_publication::submit(&mut db, &work, &evidence, test_deadline()).is_err());
        assert_eq!(
            capture_publication::next(&db, 0)?.unwrap().token,
            work.token
        );
        assert_eq!(hints(&mut db)?["moves"], serde_json::json!([]));
        db.execute_batch("DROP TRIGGER reject_review_fact")?;
        assert_eq!(
            capture_publication::submit(&mut db, &work, &evidence, test_deadline())?,
            "best_outside_candidates"
        );
        assert_eq!(forks(&mut db)?["rows"], serde_json::json!([]));
        assert!(catalog::tactics(&db, "")?.is_empty());
        drop(db);
        let mut db = Database::read(&path)?;
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "metadata",
                column_name: "dataset",
            }
            | AuthAction::Read {
                table_name: "game_better_captures",
                column_name: "game_id" | "ply" | "movement",
            }
            | AuthAction::Select
            | AuthAction::Transaction { .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let review = hints(&mut db)?;
        assert_eq!(review["dataset"], dataset);
        assert_eq!(review["game"], saved.game.id);
        assert_eq!(
            review["moves"],
            serde_json::json!([{"ply": 0, "movement": "g4f5"}])
        );
        assert_eq!(db.total_changes(), 0);
        let mut writer = Database::init(&path)?;
        let before = writer.total_changes();
        assert_eq!(
            capture_publication::submit(&mut writer, &work, &evidence, test_deadline())?,
            "best_outside_candidates"
        );
        assert_eq!(writer.total_changes(), before);

        // Detector history is private to Games. Removing it in this disposable
        // archive leaves the accepted review fact intact and supplies no work.
        assert_eq!(
            writer.execute(
                "DELETE FROM fork_findings WHERE game_id=?1 AND ply=?2",
                params![work.game, work.ply],
            )?,
            1
        );
        assert_eq!(hints(&mut db)?, review);
        assert_eq!(db.total_changes(), 0);
        assert!(capture_publication::next(&writer, 0)?.is_none());
        let before = writer.total_changes();
        let stale = capture_publication::submit(&mut writer, &work, &evidence, test_deadline())
            .expect_err("removed detector work must not accept a late submission");
        assert!(stale.is::<capture_publication::StaleWork>());
        assert_eq!(writer.total_changes(), before);

        // A separately archived occurrence can still expose the same
        // geometric fork when its root scores best. The complete material
        // proof fails, so the archived finding stays separate from Study.
        let other = pgn.replace("Opponent", "Another opponent");
        let saved = games::archive_game(chess::parse_pgn(&other, false, 1)?.remove(0)?, "Learner")?;
        let upload = writer.query_row(
            "INSERT INTO jobs(provider,username,operation,status)
             VALUES ('pgn','Learner','upload','done') RETURNING id",
            [],
            |row| row.get(0),
        )?;
        archive_upload(&mut writer, &saved, upload, 50)?;
        scan_forks(&mut writer, &saved.game.id, upload, false)?;
        let work = capture_publication::next(&writer, 0)?.unwrap();
        let mut evidence = fixture_evidence(&work, "c7b8")?;
        // Make the recorded pawn capture too weak to publish as an alternate.
        if let crate::tactic_qualification::Evidence::Evaluated { lines, .. } = &mut evidence {
            for line in lines.iter_mut().skip(1) {
                line.score = crate::tactic_qualification::Score::Centipawns { white: -200 };
            }
        }
        assert_eq!(
            capture_publication::submit(&mut writer, &work, &evidence, test_deadline())?,
            "kept",
        );
        assert_eq!(forks(&mut writer)?["rows"][0]["movement"], "c7b8");
        assert!(catalog::tactics(&writer, "")?.is_empty());
        Ok(())
    }

    #[test]
    fn archived_fork_qualifies_once_and_study_uses_the_published_answer() -> Result<()> {
        use crate::{
            capture_publication::{
                self,
                test_support::{fixture_evidence, test_deadline},
            },
            db::Database,
            review, study_store,
            tactic_worker_protocol::FindingKind,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db");
        let mut db = Database::init(&path)?;
        db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','done')", [])?;
        let pgn = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Opponent\"]\n[WhiteElo \"1250\"]\n[TimeControl \"300+3\"]\n[Site \"https://lichess.org/fixture\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"8/p7/8/1Nn2r2/8/5k2/8/6K1 w - - 0 1\"]\n\n1. Nc7 1/2-1/2";
        let saved = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        archive_upload(&mut db, &saved, 1, 50)?;
        let batch = fork_batch(&mut db, &saved.game.id, 1, false)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER reject_fork_checkpoint BEFORE UPDATE OF found ON jobs
             WHEN NEW.found=OLD.found+1 AND EXISTS(SELECT 1 FROM fork_findings)
             BEGIN SELECT RAISE(ABORT, 'fork checkpoint fixture'); END;",
        )?;
        let error = apply_detector(&mut db, &batch).expect_err("fork publication must fail with its checkpoint");
        assert!(error.to_string().contains("fork checkpoint fixture"));
        assert!(capture_publication::next(&db, 0)?.is_none());
        assert_eq!(capture_publication::status(&db)?["forks"]["found"], 0);
        let checkpoint: (String, usize, Option<String>) = db.query_row(
            "SELECT status,found,game_payload_id FROM jobs WHERE id=?1",
            [batch.job],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(checkpoint, ("running".into(), 0, batch.file.clone()));
        db.execute_batch("DROP TRIGGER reject_fork_checkpoint")?;
        apply_detector(&mut db, &batch)?;
        db.execute("INSERT INTO jobs(id,provider,username,operation,status) VALUES (10,'archive','','scan','done')", [])?;
        scan_forks(&mut db, &saved.game.id, 10, true)?;
        let work = capture_publication::next(&db, 0)?.unwrap();
        assert_eq!(work.kind, FindingKind::Fork);
        assert!(catalog::tactics(&db, "")?.is_empty());
        let evidence = fixture_evidence(&work, "b5d4")?;
        let mut ambiguous = fixture_evidence(&work, "b5d4")?;
        if let crate::tactic_qualification::Evidence::Evaluated { lines, .. } = &mut ambiguous {
            lines[1].score = crate::tactic_qualification::Score::Centipawns { white: 1 };
        }
        assert_eq!(
            crate::tactic_qualification::qualify(
                &chess::position(&work.fen)?,
                &["b5d4".into()],
                &ambiguous,
            )?,
            crate::tactic_qualification::Decision::EquivalentAlternatives
        );
        assert_eq!(
            capture_publication::submit(&mut db, &work, &evidence, test_deadline())?,
            "published"
        );
        drop(db);
        let mut db = Database::init(&path)?;
        assert_eq!(
            capture_publication::submit(&mut db, &work, &evidence, test_deadline())?,
            "published"
        );
        let archived = crate::db::Database::read(&path)?;
        assert_eq!(
            archived.query_row(
                "SELECT learner_rating FROM game_import_details",
                [],
                |row| row.get::<_, u16>(0)
            )?,
            1250
        );
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        archived.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "metadata", column_name: "dataset" }
            | AuthAction::Read {
                table_name: "games",
                column_name: "id" | "white" | "black" | "played_on" | "source_url",
            }
            | AuthAction::Read {
                table_name: "game_fork_review",
                column_name: "game_id" | "ply" | "piece" | "movement",
            }
            | AuthAction::Read {
                table_name: "game_import_details",
                column_name: "game_id" | "source" | "learner_rating" | "time_control" | "time_class",
            }
            | AuthAction::Select
            | AuthAction::Function { .. }
            | AuthAction::Transaction { .. } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let mut archived = archived;
        let dataset = crate::db::dataset(&archived)?;
        let filters = |rating| {
            serde_json::from_value(serde_json::json!({
                "dataset": dataset, "piece": "knight", "source": "pgn", "website": "lichess", "rating": rating,
                "time": "blitz"
            }))
        };
        let matched =
            serde_json::to_value(games::fork_review::browse(&mut archived, filters(1200)?)?)?;
        assert_eq!(matched["moves"], 1);
        assert_eq!(matched["games"], 1);
        assert_eq!(matched["rows"][0]["id"], saved.game.id);
        assert_eq!(matched["rows"][0]["ply"], 0);
        assert_eq!(matched["rows"][0]["movement"], "b5d4");
        let empty =
            serde_json::to_value(games::fork_review::browse(&mut archived, filters(1600)?)?)?;
        assert_eq!(empty["moves"], 0);
        assert_eq!(empty["rows"], serde_json::json!([]));
        assert_eq!(archived.total_changes(), 0);
        assert_eq!(capture_publication::status(&db)?["forks"]["found"], 1);
        let cards = catalog::tactics(&db, "")?;
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].route.moves[0], "b5d4");
        assert_eq!(cards[0].route.moves.len(), 3);
        assert!(crate::queue_store::seed_batch(&mut db)?);
        study_store::issue(&db, Some((&cards[0].id, "tactic")))?;
        let view = study_store::current(&db)?.unwrap();
        let crate::study::Activity::FullLine { puzzle, .. } = view.activity else {
            panic!("The published fork must issue as a full line");
        };
        assert!(puzzle.solution.is_none());
        let play = |step, played: &str| crate::full_line::Move {
            dataset: view.dataset.clone(),
            play: puzzle.play,
            step,
            played: Some(played.to_owned()),
        };
        let surface = review::FullLineSurface::Study;
        let first = review::move_full_line(&mut db, play(0, "b5d4"), surface)?;
        assert_eq!(first.view.step, 2);
        assert!(first.view.result.is_none());
        assert_eq!(
            db.query_row("SELECT count(*) FROM learning", [], |row| row
                .get::<_, usize>(0))?,
            0
        );
        let last = review::move_full_line(
            &mut db,
            play(2, &cards[0].route.moves[2]),
            review::FullLineSurface::Study,
        )?;
        assert_eq!(serde_json::to_value(&last)?["result"]["rating"], "Good");
        let before = db.total_changes();
        assert_eq!(
            serde_json::to_value(review::move_full_line(
                &mut db,
                play(2, &cards[0].route.moves[2]),
                review::FullLineSurface::Study,
            )?)?,
            serde_json::to_value(last)?,
        );
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn final_capture_turn_counts_index_trigger_and_progress_writes_in_the_budget() -> Result<()> {
        use crate::job_store::{Admission, NewJob, StartJob};

        let directory = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&directory.path().join("row-budget.sqlite3"))?;
        let game = games::archive_game(
            chess::parse_pgn(
                "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Opponent\"]\n\n1. e4 e5 1-0",
                false,
                1,
            )?
            .remove(0)?,
            "Learner",
        )?;
        let Acceptance::Added(game) = games::accept_game(&db, &game)? else {
            panic!("new fixture game")
        };
        let parent = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "archive".into(), operation: "scan".into() }),
            &Admission::Enabled,
        )?;
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, parent);
        start_scan(&mut db, parent, "fixture-cursor")?;
        let comparison = stage(
            &db,
            parent,
            job_store::scan_operation(Detector::Repertoire, true),
        )?;
        let capture = stage(
            &db,
            parent,
            job_store::scan_operation(Detector::Capture, true),
        )?;
        complete(&db, comparison, &game)?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [capture])?;
        crate::game_payload_store::create_legacy(&db, "fixture", crate::game_payload_store::Kind::Detector, 0)?;
        seal_detector(&mut db, capture, &game, "fixture")?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [capture])?;
        let findings = (0..MAX_FINDINGS_PER_APPLY)
            .map(|ply| {
                Observation::Capture(scanner::CaptureFinding {
                    ply,
                    position: "fixture".into(),
                    fen: "fixture".into(),
                    played: "e2e4".into(),
                    captures: vec!["d1d5".into()],
                })
            })
            .collect();
        let before = db.total_changes();
        apply_detector(
            &mut db,
            &DetectorBatch {
                job: capture,
                detector: Detector::Capture,
                version: 1,
                game,
                file: Some("fixture".into()),
                before: 0,
                after: 1,
                prefixes: Default::default(),
                findings,
                finished: true,
                cursor: Some("advanced".into()),
            },
        )?;
        let changes = db.total_changes() - before;
        assert!(changes > 2 * MAX_FINDINGS_PER_APPLY as u64 && changes <= MAX_APPLY_ROWS);
        Ok(())
    }

    #[test]
    fn retry_publication_uses_saved_capture_and_leaves_archive_and_scan_complete() -> Result<()> {
        let directory = tempfile::tempdir()?;
        // Capture v1 is a retained detector. Let the last admitting release
        // assign the game, then recover and apply the sealed job on the current schema.
        let path = directory.path().join("tempo.sqlite3");
        let mut db = crate::db::Database::predecessor(&path, crate::db::OPENING_CORRECTION_SCHEMA)?;
        db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','done')", [])?;
        let text = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Opponent\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1\"]\n\n1. Ke2 1/2-1/2";
        let game = games::archive_game(chess::parse_pgn(text, false, 1)?.remove(0)?, "Learner")?;
        archive_upload(&mut db, &game, 1, 10)?;
        archive_upload(&mut db, &game, 1, 20)?;
        let scan = stage(&db, 1, job_store::scan_operation(Detector::Capture, false))?;
        drop(db);
        crate::db::Database::migrate_games(&path)?;
        let mut db = crate::db::Database::init(&path)?;
        assert_eq!(
            job_store::pending_game(&db, scan)?.as_deref(),
            Some(game.game.id.as_str())
        );
        let bytes = prepare_tactics(
            &db,
            &game.game.id,
            Detector::Capture,
            scanner::CAPTURE_V1,
            Instant::now() + std::time::Duration::from_secs(5),
        )?;
        let findings = serde_json::Deserializer::from_slice(&bytes)
            .into_iter::<Observation>()
            .collect::<std::result::Result<Vec<_>, _>>()?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [scan])?;
        crate::game_payload_store::stage_fixture(&mut db, "fixture", crate::game_payload_store::Kind::Detector, &bytes)?;
        seal_detector(&mut db, scan, &game.game.id, "fixture")?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [scan])?;
        let batch = DetectorBatch {
            job: scan,
            detector: Detector::Capture,
            version: 1,
            game: game.game.id.clone(),
            file: Some("fixture".into()),
            before: 0,
            after: bytes.len() as u64,
            prefixes: Default::default(),
            findings,
            finished: true,
            cursor: None,
        };
        apply_detector(&mut db, &batch)?;
        assert!(apply_detector(&mut db, &batch).is_err());
        assert!(job_store::pending_game(&db, scan)?.is_none());
        assert_eq!(
            db.query_row("SELECT count(*) FROM missed_captures", [], |r| r
                .get::<_, usize>(0))?,
            1
        );
        assert!(catalog::tactics(&db, "")?.is_empty());
        crate::capture_publication::test_support::publish_fixture(&mut db)?;
        let original_tactic: (String, String) =
            db.query_row("SELECT id, route FROM tactics", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        assert_eq!(catalog::tactics(&db, "")?.len(), 1);

        // The same sealed path must reject evidence from an unregistered
        // revision, including when its accepted job and checkpoint match.
        let program: TacticProgram = |decisions, _, emit| {
            for decision in decisions {
                if let Some(mut finding) = scanner::capture(decision) {
                    finding.captures.truncate(1);
                    emit(Observation::Capture(finding))?;
                }
            }
            Ok(())
        };
        let replacement = collect_tactics(
            &db,
            &game.game.id,
            Detector::Capture,
            program,
            Instant::now() + std::time::Duration::from_secs(5),
        )?;
        let findings = serde_json::Deserializer::from_slice(&replacement)
            .into_iter::<Observation>()
            .collect::<std::result::Result<Vec<_>, _>>()?;
        db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','','scan','done')", [])?;
        let parent = db.last_insert_rowid();
        let second = stage(
            &db,
            parent,
            job_store::scan_operation(Detector::Capture, false),
        )?;
        db.execute(
            "UPDATE jobs SET status='running',detector_version=2 WHERE id=?1",
            [second],
        )?;
        crate::game_payload_store::stage_fixture(&mut db, "replacement", crate::game_payload_store::Kind::Detector, &replacement)?;
        seal_detector(&mut db, second, &game.game.id, "replacement")?;
        db.execute("UPDATE jobs SET status='running' WHERE id=?1", [second])?;
        let error = apply_detector(
            &mut db,
            &DetectorBatch {
                job: second,
                detector: Detector::Capture,
                version: 2,
                game: game.game.id,
                file: Some("replacement".into()),
                before: 0,
                after: replacement.len() as u64,
                finished: true,
                prefixes: Default::default(),
                findings,
                cursor: None,
            },
        ).expect_err("the sealed detector revision has no registered codec");
        assert!(error.to_string().contains("unexpected detector observation"));
        let mut versions = db.prepare(
            "SELECT detector_version,json_array_length(captures) FROM missed_captures ORDER BY detector_version",
        )?;
        let lengths = versions
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(lengths, [(1, 2)]);
        assert_eq!(
            db.query_row("SELECT id,route FROM tactics", [], |row| Ok((
                row.get(0)?,
                row.get(1)?
            )))?,
            original_tactic,
        );
        assert!(!db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE parent_id=?1 AND operation='publish')",
            [second],
            |row| row.get::<_, bool>(0)
        )?);
        Ok(())
    }
}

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

pub(crate) fn tactic_scan_status(db: &mut Connection, query: TacticStatusQuery) -> Result<TacticStatus> {
    let snapshot = db.transaction()?;
    let dataset = crate::db::dataset(&snapshot)?;
    ensure!(dataset == query.dataset, games::DatasetChanged);
    Ok(TacticStatus {
        dataset,
        progress: job_store::tactic_scan_progress(&snapshot)?,
        qualification_pending: capture_publication::simplest::review_pending(&snapshot)?,
    })
}

#[cfg(test)]
mod retained_collection_tests;
