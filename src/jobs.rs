mod activity_progress;
use crate::{
    game_feedback, game_pipeline,
    games::{ARCHIVE_RESUME_PAGE, ArchiveGame},
    job_store::{self, FailedTurn, Job},
    providers::{self, Feed, Provider},
    scanner::{Detector, Observation},
    game_payload_store::Kind,
    uploads::Staging,
    writer::Writer,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, Utc};
#[cfg(test)]
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom},
    path::Path,
    time::{Duration, Instant},
};

mod reads;
pub(crate) use crate::job_store::{
    Admission, JobView, NewJob, StartJob, WorkerUnavailable,
};
use reads::JobReads;
const GAME_TURN: Duration = Duration::from_secs(60);
const CLAIM_WAIT: Duration = Duration::from_secs(2);
const DAILY_SYNC_POLL: Duration = Duration::from_secs(60);
const ARCHIVE_TURN_INTERVAL: Duration = Duration::from_millis(100);
const ARCHIVE_APPLY_FINDINGS: usize = 4;

const MATE_REVIEW_SEED_RETRY: Duration = Duration::from_secs(1);
const COLLECTION_INTAKE_INTERVAL: Duration = Duration::from_secs(1);
const MATE_APPLY_INTERVAL: Duration = Duration::from_millis(500);

fn daily_sync_day(now: NaiveDateTime) -> NaiveDate {
    let cutoff = NaiveTime::from_hms_opt(23, 45, 0).unwrap();
    if now.time() >= cutoff {
        now.date().succ_opt().unwrap_or(now.date())
    } else {
        now.date()
    }
}

#[derive(Clone)]
enum ArchiveSettlement {
    Retry(i64),
    Failed(FailedTurn),
}

fn settle_archive_turn(writer: &Writer, deadline: Instant, settlement: ArchiveSettlement) -> Result<()> {
    writer.archive_write(deadline, move |tx| match settlement {
        ArchiveSettlement::Retry(job) => job_store::yield_turn(tx, job, None, 0),
        ArchiveSettlement::Failed(failed) => job_store::fail_turn(tx, &failed),
    })
}

fn claim_worker_turn(
    writer: &Writer,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    staging: &Staging,
    prior: Option<FailedTurn>,
    allow_mate_maintenance: bool,
    archive_settlement: &mut Option<ArchiveSettlement>,
    next_archive_turn: &mut Instant,
) -> Result<Option<Job>> {
    // The optional writer gives admitted foreground and required work priority.
    // Try one settlement at its own deadline even when the Games queue has work.
    if Instant::now() >= *next_archive_turn
        && let Some(settlement) = archive_settlement.clone()
    {
        match settle_archive_turn(writer, Instant::now() + CLAIM_WAIT, settlement) {
            Ok(()) => {
                *archive_settlement = None;
                staging.request_reclaim();
            }
            Err(error) if turn_can_resume(&error) => {}
            Err(error) => eprintln!("Could not settle archive turn: {error:#}"),
        }
        *next_archive_turn = Instant::now() + ARCHIVE_TURN_INTERVAL;
    }
    let allow_archive_scan = archive_settlement.is_none() && Instant::now() >= *next_archive_turn;
    writer.recovery_until(Instant::now() + CLAIM_WAIT, shutdown, move |db| {
        job_store::claim(db, prior.as_ref(), allow_mate_maintenance, allow_archive_scan)
    })
}

pub fn worker(
    path: &Path,
    writer: Writer,
    staging: Staging,
    shutdown: tokio::sync::watch::Receiver<bool>,
    ready: tokio::sync::watch::Sender<bool>,
) -> Result<()> {
    let db = JobReads::open(path)?;
    let progress = (!cfg!(test)).then(|| activity_progress::Observer::start(path));
    let sleep = |delay| {
        let mut stop = shutdown.clone();
        tokio::runtime::Handle::current().block_on(async {
            let _ = tokio::time::timeout(delay, stop.wait_for(|stopping| *stopping)).await;
        });
    };
    while !*shutdown.borrow() {
        match writer.recovery_until(
            Instant::now() + CLAIM_WAIT,
            &shutdown,
            job_store::recover_running,
        ) {
            Ok(128) => {}
            Ok(_) => break,
            Err(error) if *shutdown.borrow() => {
                return stopped_writer(error).context("Games job recovery failed while stopping");
            }
            Err(error) => {
                eprintln!("Games worker could not recover jobs: {error}");
                sleep(CLAIM_WAIT);
            }
        }
    }
    if *shutdown.borrow() {
        return Ok(());
    }
    let feed = Feed::new(shutdown.clone());
    ready.send_replace(true);
    let mut failed: Option<FailedTurn> = None;
    let mut deferred = None;
    let mut archive_settlement = None;
    let mut mate_maintenance = None;
    let mut next_sync_check = Instant::now();
    let mut next_archive_turn = Instant::now();
    let mut next_mate_seed = Some(Instant::now());
    let mut next_collection_scan = Instant::now();
    let mut next_collection_reuse = next_collection_scan;
    let mut next_cutoff_repair = next_collection_scan;
    let mut next_cutoff_reuse = next_collection_scan;
    let mut next_collection_study = next_collection_scan;
    let mut next_random_seed = Some(next_collection_scan);
    while !*shutdown.borrow() {
        if let Some(job) = deferred {
            match yield_turn(&writer, Instant::now() + CLAIM_WAIT, job, None, 0) {
                Ok(()) => deferred = None,
                Err(error) if error.is::<crate::writer::Unavailable>() => {
                    sleep(Duration::from_millis(100));
                    continue;
                }
                Err(error) => return Err(error).context("Could not requeue a deferred Games turn"),
            }
        }
        if Instant::now() >= next_sync_check {
            next_sync_check = Instant::now() + DAILY_SYNC_POLL;
            let day = daily_sync_day(Local::now().naive_local());
            if let Err(error) =
                writer.recovery_until(Instant::now() + CLAIM_WAIT, &shutdown, move |db| {
                    job_store::admit_daily_sync(db, day)
                })
            {
                if *shutdown.borrow() {
                    return stopped_writer(error)
                        .context("Scheduled Games sync failed while stopping");
                }
                eprintln!("Could not schedule game sync: {error:#}");
            }
        }
        if next_mate_seed.is_some_and(|due| Instant::now() >= due) {
            match writer.archive_write(Instant::now() + CLAIM_WAIT, job_store::seed_mate_review_recovery) {
                Ok(()) => next_mate_seed = None,
                Err(error) => {
                    next_mate_seed = Some(Instant::now() + MATE_REVIEW_SEED_RETRY);
                    if !turn_can_resume(&error) {
                        eprintln!("Could not seed mate review recovery: {error:#}");
                    }
                }
            }
        }
        if next_random_seed.is_some_and(|due| Instant::now() >= due) {
            let deadline = Instant::now() + ARCHIVE_TURN_INTERVAL;
            next_random_seed = match writer.archive_write(deadline, crate::db::random_index::advance) {
                Ok(true) => None,
                Ok(false) => Some(Instant::now() + ARCHIVE_TURN_INTERVAL),
                Err(error) => {
                    if !turn_can_resume(&error) {
                        eprintln!("Could not prepare random game puzzles: {error:#}");
                    }
                    Some(Instant::now() + COLLECTION_INTAKE_INTERVAL)
                }
            };
        }
        if Instant::now() >= next_collection_scan {
            match writer.archive_write(Instant::now() + CLAIM_WAIT, job_store::advance_puzzle_intake) {
                Ok(admissions) => admissions.emit(),
                Err(error) if turn_can_resume(&error) => {}
                Err(error) => eprintln!("Could not admit puzzle collection scans: {error:#}"),
            }
            next_collection_scan = Instant::now() + COLLECTION_INTAKE_INTERVAL;
        }
        if Instant::now() >= next_cutoff_repair {
            next_cutoff_repair = Instant::now() + COLLECTION_INTAKE_INTERVAL;
            if db.trend_rechecks_pending().unwrap_or(false) {
                match writer.archive_write(Instant::now()+CLAIM_WAIT,crate::capture_publication::simplest::admit_rechecks) {
                    Ok(admissions) => admissions.emit(),
                    Err(error) if turn_can_resume(&error) => {},
                    Err(error) => eprintln!("Could not admit tactical history: {error:#}"),
                }
            }
            if db.trend_redate_pending().unwrap_or(false)
                && let Err(error) = writer.archive_write(Instant::now()+CLAIM_WAIT, crate::games::trends::redate)
                && !turn_can_resume(&error) {
                eprintln!("Could not refresh tactical dates: {error:#}");
            }
            if db.cutoff_repair_pending().unwrap_or(false) {
                match writer.archive_write(Instant::now() + CLAIM_WAIT, crate::game_pipeline::advance_assignments) {
                    Ok(()) => {},
                    Err(error) if turn_can_resume(&error) => {},
                    Err(error) => eprintln!("Could not repair assignment scope: {error:#}"),
                }
            }
            if db.qualification_pending().unwrap_or(false) {
                match writer.archive_write(Instant::now() + CLAIM_WAIT,crate::game_pipeline::advance_tactic_scope) {
                    Ok(()) => {},
                    Err(error) if turn_can_resume(&error) => {},
                    Err(error) => eprintln!("Could not repair game tactic scope: {error:#}"),
                }
            }
        }
        if Instant::now() >= next_cutoff_reuse {
            next_cutoff_reuse=Instant::now()+COLLECTION_INTAKE_INTERVAL;
            if db.cutoff_reuse_pending().unwrap_or(false) {
                match writer.archive_write(Instant::now()+CLAIM_WAIT,crate::game_pipeline::advance_tactic_reuse) {
                    Ok(())=>{},
                    Err(error) if turn_can_resume(&error)=>{},
                    Err(error)=>eprintln!("Could not repair retained collection scope: {error:#}"),
                }
            }
        }
        if Instant::now() >= next_collection_reuse {
            match writer.archive_write(Instant::now() + CLAIM_WAIT, |tx| {
                crate::capture_publication::simplest::advance_collection_reuse(
                    tx,
                    Utc::now().timestamp(),
                    crate::game_pipeline::collection_admission(tx),
                )
            }) {
                Ok(admissions) => admissions.emit(),
                Err(error) if turn_can_resume(&error) => {}
                Err(error) => eprintln!("Could not reuse scored puzzle evidence: {error:#}"),
            }
            next_collection_reuse = Instant::now() + COLLECTION_INTAKE_INTERVAL;
        }
        if Instant::now() >= next_collection_study {
            let result = (|| {
                let day = crate::learning::day_at(Utc::now().timestamp())?;
                let first = crate::daily_store::game_puzzle_start(&day)?;
                writer.archive_write(Instant::now() + CLAIM_WAIT, move |tx| {
                    crate::game_puzzles::prepare_study(tx, &first, &day)
                })
            })();
            next_collection_study = Instant::now() + match result {
                Ok(true) => COLLECTION_INTAKE_INTERVAL,
                Ok(false) => Duration::from_secs(15),
                Err(error) => {
                    if !turn_can_resume(&error) {
                        eprintln!("Could not prepare game puzzles for Study: {error:#}");
                    }
                    COLLECTION_INTAKE_INTERVAL
                }
            };
        }
        let allow_mate_maintenance = mate_maintenance.is_none_or(|due| Instant::now() >= due);
        match claim_worker_turn(
            &writer,
            &shutdown,
            &staging,
            failed.clone(),
            allow_mate_maintenance,
            &mut archive_settlement,
            &mut next_archive_turn,
        ) {
            Ok(Some(job)) => {
                let deadline = Instant::now() + GAME_TURN;
                let started = Instant::now();
                let result = db.within_turn(deadline, || {
                    run(
                        &db,
                        &writer,
                        &feed,
                        &staging,
                        &job,
                        deadline,
                        &mut mate_maintenance,
                    )
                });
                use tempo_activity_wire::{timing, Operation, Outcome};
                timing(Operation::GamesTurn, if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
                if let Some(progress) = &progress
                    && let Some((detector, whole_archive)) = job_store::scan_detector(&job.operation)
                    && !matches!(job.operation.as_str(), "collection_mate_live" | "collection_material_live" | "mate_backfill")
                {
                    progress.offered(activity_progress::Address {
                        id: job.id,
                        detector,
                        whole_archive,
                        collection: job_store::collection_op(&job.operation),
                    });
                }
                let archive_maintenance = job.archive_maintenance;
                if archive_maintenance {
                    next_archive_turn = Instant::now() + ARCHIVE_TURN_INTERVAL;
                }
                let result = match result {
                    Err(error) if turn_can_resume(&error) => {
                        if *shutdown.borrow() {
                            return Ok(());
                        }
                        if archive_maintenance {
                            archive_settlement = Some(ArchiveSettlement::Retry(job.id));
                        } else {
                            deferred = Some(job.id);
                            sleep(Duration::from_millis(100));
                        }
                        failed = None;
                        continue;
                    }
                    Err(error) if error.is::<providers::Stopping>() => return Ok(()),
                    result => result,
                };
                let failure = result.err().map(|error| {
                    staging.forget_worker_output(job.id);
                    eprintln!(
                        "Games job {} failed at its last checkpoint: {error:#}",
                        job.id
                    );
                    FailedTurn {
                        job_id: job.id,
                        message: error.to_string(),
                    }
                });
                if archive_maintenance {
                    archive_settlement = failure.map(ArchiveSettlement::Failed);
                    failed = None;
                } else {
                    failed = failure;
                }
            }
            Ok(None) => {
                if failed.take().is_some() {
                    staging.request_reclaim();
                }
                let wait = mate_maintenance.and_then(|due| due.checked_duration_since(Instant::now()));
                if wait.is_some() || allow_mate_maintenance {
                    let wait = wait.unwrap_or(Duration::from_secs(1));
                    let until_archive = next_archive_turn.saturating_duration_since(Instant::now());
                    let wait = if until_archive.is_zero() { wait } else { wait.min(until_archive) };
                    let wait = next_random_seed.map_or(wait, |due| wait.min(due.saturating_duration_since(Instant::now())));
                    let mut stop = shutdown.clone();
                    tokio::runtime::Handle::current().block_on(async {
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {}
                            _ = stop.wait_for(|stopping| *stopping) => {}
                            _ = staging.reclaim_progress() => {}
                        }
                    });
                }
            }
            Err(error) if *shutdown.borrow() => {
                return stopped_writer(error).context("Games job claim failed while stopping");
            }
            Err(error) => {
                eprintln!("Games worker could not claim work: {error}");
                sleep(CLAIM_WAIT);
            }
        }
    }
    Ok(())
}

fn turn_can_resume(error: &anyhow::Error) -> bool {
    error.is::<crate::uploads::Unavailable>()
        || error.is::<crate::writer::Unavailable>()
        || error.downcast_ref::<std::io::Error>().is_some_and(|error| {
            error.kind() == std::io::ErrorKind::TimedOut
        })
        || error.downcast_ref::<rusqlite::Error>().is_some_and(|error| {
            matches!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy
                    | rusqlite::ErrorCode::DatabaseLocked
                    | rusqlite::ErrorCode::OperationInterrupted)
            )
        })
}

fn stopped_writer(error: anyhow::Error) -> Result<()> {
    if error.is::<crate::writer::Unavailable>() {
        Ok(())
    } else {
        Err(error)
    }
}

/// Each worker turn either seals one immutable game analysis or applies one
/// batch from the exact sealed file. Repertoire edits cannot change a retry.
fn detector_turn(
    db: &JobReads,
    writer: &Writer,
    staging: &Staging,
    job: &Job,
    detector: Detector,
    whole_archive: bool,
    deadline: Instant,
    mate_maintenance: &mut Option<Instant>,
) -> Result<bool> {
    let id = job.id;
    let mate_maintenance_job = matches!(job.operation.as_str(), "mate_audit" | "mate_backfill");
    let paced_writer = whole_archive || mate_maintenance_job;
    let (version, sealed) = db.detector_checkpoint(id)?;
    let cursor = if whole_archive {
        let cursor = ArchiveCheckpoint::decode(db.cursor(id)?.as_deref())?;
        // Freeze older plain-ID checkpoints once before reading any archive work.
        let cursor = match cursor {
            ArchiveCheckpoint::Unfrozen { after } => {
                let legacy = ArchiveCheckpoint::Legacy {
                    through: db.archive_end()?,
                    after,
                };
                let saved = if sealed.is_some() {
                    legacy
                } else {
                    legacy.into_ordinal(db)?
                };
                yield_archive_turn(writer, deadline, id, Some(serde_json::to_string(&saved)?))?;
                return Ok(true);
            }
            legacy @ ArchiveCheckpoint::Legacy { .. } if sealed.is_none() => {
                let saved = legacy.into_ordinal(db)?;
                yield_archive_turn(writer, deadline, id, Some(serde_json::to_string(&saved)?))?;
                return Ok(true);
            }
            cursor => cursor,
        };
        Some(cursor)
    } else {
        None
    };
    if let Some((game, file)) = sealed {
        let excluded = detector != Detector::Repertoire && db.cutoff_excluded(&game, detector)?;
        let (findings, after, finished) = read_detector_batch(
            db,
            &file,
            job.window_offset,
            detector_batch_limit(detector,paced_writer,excluded),
            deadline,
        )?;
        let cursor = cursor
            .map(|cursor| {
                if !finished {
                    return Ok(cursor);
                }
                let ordinal = db.archive_ordinal(&game)?;
                cursor.after_game(ArchiveGame {
                    ordinal,
                    id: game.clone(),
                })
            })
            .transpose()?;
        let batch = game_pipeline::DetectorBatch {
            job: id,
            detector,
            version,
            prefixes: if detector == Detector::Repertoire {
                db.mismatch_prefixes(&game, version, &findings)?
            } else {
                Default::default()
            },
            game,
            file: Some(file),
            before: job.window_offset,
            after,
            findings,
            finished,
            cursor: cursor
                .map(|cursor| serde_json::to_string(&cursor))
                .transpose()?,
        };
        let released = batch.finished;
        let audits = if excluded || job_store::collection_op(&job.operation) {
            game_pipeline::MaterialAudits::new()
        } else {
            db.prepare_material_audits(&batch, deadline)?
        };
        let pace_mate = mate_maintenance_job && !batch.findings.is_empty();
        let admissions = if paced_writer || excluded {
            writer.archive_write(deadline, move |tx| {
                // An enriched date may have made previously retired work
                // eligible after its audit preparation was skipped.
                if excluded {
                    ensure!(crate::game_tactics_cutoff::detector_excluded(tx, &batch.game, batch.detector)?, crate::writer::Unavailable);
                }
                game_pipeline::apply_detector_in(tx, &batch, &audits)
            })?
        } else {
            writer.background_until(deadline, move |db| game_pipeline::apply_prepared_detector(db, &batch, &audits))?
        };
        if pace_mate {
            *mate_maintenance = Some(Instant::now() + MATE_APPLY_INTERVAL);
        }
        admissions.emit();
        if released {
            staging.request_reclaim();
        }
        return Ok(true);
    }
    if detector != Detector::Repertoire
        && let Some(game) = db.output_basis(id)?
        && db.cutoff_excluded(&game, detector)?
    {
        // Reuse completely written pre-cutoff detector bytes; retire a torn
        // disposable proposal without repeating any discovery search.
        writer.archive_write(deadline, move |tx| job_store::settle_cutoff_proposal(tx, id, &game, detector))?;
        staging.request_reclaim();
        return Ok(true);
    }
    let cutoff_revision = if detector != Detector::Repertoire { db.cutoff_revision()? } else { 0 };
    let (game, next_cursor) = match cursor {
        Some(ArchiveCheckpoint::Ordinal { mut v2 }) => match v2.next(db, detector)? {
            ArchiveStep::Game(game) => {
                v2.after_ordinal = game.ordinal;
                (Some(game.id), Some(ArchiveCheckpoint::Ordinal { v2 }))
            }
            ArchiveStep::SkipTo(ordinal) => {
                v2.after_ordinal = ordinal;
                let saved = serde_json::to_string(&ArchiveCheckpoint::Ordinal { v2 })?;
                if detector != Detector::Repertoire {
                    writer.archive_write(deadline, move |tx| job_store::skip_cutoff_page(tx, id, &saved, cutoff_revision))?;
                } else {
                    yield_archive_turn(writer, deadline, id, Some(saved))?;
                }
                return Ok(true);
            }
            ArchiveStep::Complete => (None, None),
        },
        Some(_) => bail!("archive checkpoint was not converted"),
        None => {
            let game = if detector == Detector::Repertoire {
                match db.feedback_cursor(id)? {
                    Some(progress) => Some(progress.game),
                    None => db.pending_game(id)?,
                }
            } else {
                match db.output_basis(id)? {
                    Some(game) => Some(game),
                    None => db.pending_tactic_game(id)?,
                }
            };
            (game, None)
        }
    };
    let Some(game) = game else { return Ok(false) };
    let next_cursor = next_cursor
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    if detector != Detector::Repertoire && db.cutoff_excluded(&game, detector)? {
        let skip = move |tx: &rusqlite::Transaction<'_>| job_store::skip_cutoff_game(tx, id, &game, next_cursor.as_deref(), detector);
        writer.archive_write(deadline, skip)?;
        staging.request_reclaim();
        return Ok(true);
    }
    if detector == Detector::Repertoire {
        let started = Instant::now();
        let result = if paced_writer {
            writer.archive_write(deadline, move |tx| {
                game_pipeline::feed_feedback_in(tx, id, &game, next_cursor.as_deref())
            })
        } else {
            writer.background_until(deadline, move |db| {
                game_pipeline::feed_feedback(db, id, &game, next_cursor.as_deref())
            })
        };
        use tempo_activity_wire::{timing, Operation, Outcome};
        timing(Operation::OpeningScan, if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
        return result.map(|_| true);
    }
    let produce = || {
        let started = Instant::now();
        let result = if job_store::collection_op(&job.operation) {
            db.collection_tactic_plan(&game, detector, version, deadline)
        } else {
            db.tactic_plan(&game, detector, version, deadline)
        };
        use tempo_activity_wire::{timing, Outcome};
        timing(activity_progress::operation(detector), if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
        result
    };
    let file = if paced_writer {
        staging.paced_output_until(writer, id, Kind::Detector, &game, deadline, produce)?
    } else {
        staging.output_until(writer, id, Kind::Detector, &game, deadline, produce)?
    };
    let Some(file) = file else {
        let batch = game_pipeline::DetectorBatch {
            job: id,
            detector,
            version,
            game,
            file: None,
            before: job.window_offset,
            after: 0,
            findings: Vec::new(),
            prefixes: Default::default(),
            finished: true,
            cursor: next_cursor,
        };
        let audits = game_pipeline::MaterialAudits::new();
        let admissions = if paced_writer {
            writer.archive_write(deadline, move |tx| game_pipeline::apply_detector_in(tx, &batch, &audits))?
        } else {
            writer.background_until(deadline, move |db| game_pipeline::apply_prepared_detector(db, &batch, &audits))?
        };
        admissions.emit();
        staging.request_reclaim();
        return Ok(true);
    };
    if paced_writer {
        writer.archive_write(deadline, move |tx| job_store::seal_detector(tx, id, &game, &file))?;
    } else {
        writer.background_until(deadline, move |db| game_pipeline::seal_detector(db, id, &game, &file))?;
    }
    Ok(true)
}

fn feedback_turn(
    db: &JobReads,
    writer: &Writer,
    staging: &Staging,
    job: &Job,
    deadline: Instant,
) -> Result<()> {
    let id = job.id;
    let claim = db.feedback_claim(id)?;
    let (version, sealed) = db.detector_checkpoint(id)?;
    ensure!(
        game_feedback::supports_report_version(version),
        "unsupported repertoire comparator version"
    );
    let Some((game, file)) = sealed else {
        let game = claim.pair.game.clone();
        let basis = claim.generation.to_string();
        let file = staging.paced_output_until(writer, id, Kind::Comparison, &basis, deadline, || {
            db.feedback_plan(claim.pair, version, deadline)
        })?.context("comparison produced an empty report")?;
        return writer.archive_write(deadline, move |tx| job_store::seal_detector(tx, id, &game, &file));
    };
    ensure!(game == claim.pair.game, "sealed comparison game changed");
    let generation = claim.generation;
    let read = || -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        db.payload(&file, deadline)?
            .take((game_feedback::MAX_REPORT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let batch = match read() {
        Ok(bytes) => db.decode_feedback(
            id,
            claim,
            version,
            file.clone(),
            job.window_offset.try_into()?,
            bytes,
        ),
        Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|cause| {
            matches!(cause.kind(), ErrorKind::NotFound | ErrorKind::InvalidData)
        }) => Err(error),
        Err(error) => return Err(error.context("Could not read the sealed comparison. Retry to resume it.")),
    };
    let batch = match batch {
        Ok(batch) => batch,
        Err(error) if error.is::<game_feedback::DamagedCheckpoint>()
            || error.downcast_ref::<std::io::Error>().is_some_and(|cause| {
                matches!(cause.kind(), ErrorKind::NotFound | ErrorKind::InvalidData)
            }) => {
            writer.archive_write(deadline, move |tx| {
                game_feedback::fail_damaged_checkpoint(tx, id, generation, &file)
            })?;
            return Err(
                error.context("Could not read the saved comparison. Retry to recompute it.")
            );
        }
        Err(error) => return Err(error),
    };
    writer.archive_write(deadline, move |tx| game_feedback::apply_in(tx, &batch))
}

#[cfg(test)]
pub(crate) fn run_feedback_turn_for_test(
    path: &Path,
    writer: &Writer,
    job: &Job,
    deadline: Instant,
    interrupt_prefix: bool,
) -> Result<()> {
    let reads = JobReads::open(path)?;
    reads.within_turn(deadline, || {
        if interrupt_prefix {
            reads.interrupt_prefix_query();
        }
        feedback_turn(&reads, writer, &Staging::default(), job, deadline)
    })
}

fn detector_batch_limit(detector: Detector, paced: bool, excluded: bool) -> usize {
    let limit = game_pipeline::max_findings_per_apply(detector);
    if paced || excluded { limit.min(ARCHIVE_APPLY_FINDINGS) } else { limit }
}

fn read_detector_batch(
    db: &JobReads,
    file: &str,
    offset: u64,
    limit: usize,
    deadline: Instant,
) -> Result<(Vec<Observation>, u64, bool)> {
    let mut input = BufReader::new(db.payload(file, deadline)?);
    input.seek(SeekFrom::Start(offset))?;
    let mut findings = Vec::with_capacity(limit);
    let mut after = offset;
    let mut line = Vec::new();
    for _ in 0..limit {
        line.clear();
        let read = (&mut input).take(game_pipeline::DETECTOR_RECORD_BYTES as u64).read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok((findings, after, true));
        }
        ensure!(line.last() == Some(&b'\n'), "invalid detector record");
        findings.push(serde_json::from_slice(&line)?);
        after += read as u64;
    }
    Ok((findings, after, input.fill_buf()?.is_empty()))
}

fn run(
    db: &JobReads,
    writer: &Writer,
    feed: &Feed,
    staging: &Staging,
    job: &Job,
    deadline: Instant,
    mate_maintenance: &mut Option<Instant>,
) -> Result<()> {
    let id = job.id;
    match (job.provider.as_str(), job.operation.as_str()) {
        ("pgn", "upload") => {
            let upload = db.upload(id)?;
            let offset = if job.replay_upload {
                job.window_offset
            } else {
                db.cursor(id)?
                    .as_deref()
                    .map(str::parse::<u64>)
                    .transpose()?
                    .unwrap_or(0)
            };
            let upload = upload.context("accepted PGN payload is missing")?;
            let record =
                providers::upload_record(db.payload(&upload, deadline)?, offset, &job.username)?;
            let replay = job.replay_upload;
            match record {
                Some((Some(game), next)) => {
                    return writer.background_until(deadline, move |db| {
                        if replay {
                            game_pipeline::archive_replayed_upload(db, &game, id, next)
                        } else {
                            game_pipeline::archive_upload(db, &game, id, next)
                        }
                    });
                }
                Some((None, next)) => {
                    if replay {
                        return writer.background_until(deadline, move |db| {
                            job_store::reject_staged_record(db, id, next)
                        });
                    }
                    return yield_turn(writer, deadline, id, Some(next.to_string()), 1);
                }
                None => {}
            }
        }
        ("archive", "mate_review_recovery") => {
            let prepared = db.recover_mate_review(id, deadline)?;
            return writer.archive_write(deadline, move |tx| prepared.apply(tx, id));
        }
        ("archive", "scan") => {
            let cursor = ArchiveCheckpoint::decode(db.cursor(id)?.as_deref())?.into_ordinal(db)?;
            let saved = serde_json::to_string(&cursor)?;
            writer.archive_write(deadline, move |tx| job_store::start_archive_scan(tx, id, &saved))?.emit();
            return Ok(());
        }
        ("archive", "compare_game") => return feedback_turn(db, writer, staging, job, deadline),
        ("archive", operation) if job_store::scan_detector(operation).is_some() => {
            let (detector, whole_archive) = job_store::scan_detector(operation).unwrap();
            if detector_turn(
                db,
                writer,
                staging,
                job,
                detector,
                whole_archive,
                deadline,
                mate_maintenance,
            )? {
                return Ok(());
            }
        }
        (name, "all" | "new") => {
            return provider_turn(
                db,
                writer,
                feed,
                staging,
                job,
                Provider::named(name).context("unknown provider")?,
                deadline,
            );
        }
        _ => bail!("unknown provider"),
    }
    let provider = job.provider.clone();
    let username = job.username.to_ascii_lowercase();
    if job.archive_maintenance {
        writer.archive_write(deadline, move |tx| {
            job_store::complete_in(tx, id, &provider, &username, None)
        })
    } else {
        writer.background_until(deadline, move |db| {
            job_store::complete(db, id, &provider, &username, None)
        })
    }
}

fn yield_archive_turn(
    writer: &Writer,
    deadline: Instant,
    id: i64,
    cursor: Option<String>,
) -> Result<()> {
    writer.archive_write(deadline, move |tx| job_store::yield_turn(tx, id, cursor.as_deref(), 0))
}

fn yield_turn(
    writer: &Writer,
    deadline: Instant,
    id: i64,
    cursor: Option<String>,
    rejected: usize,
) -> Result<()> {
    writer.background_until(deadline, move |db| {
        let tx = db.transaction()?;
        job_store::yield_turn(&tx, id, cursor.as_deref(), rejected)?;
        tx.commit()?;
        Ok(())
    })
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ArchiveCheckpoint {
    Ordinal {
        v2: ArchiveCursor,
    },
    Legacy {
        through: i64,
        after: String,
    },
    #[serde(skip)]
    Unfrozen {
        after: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveCursor {
    through: i64,
    after_ordinal: i64,
    legacy_after_id: Option<String>,
}

impl ArchiveCheckpoint {
    fn decode(saved: Option<&str>) -> Result<Self> {
        match saved {
            Some(json) if json.starts_with('{') => {
                let checkpoint = serde_json::from_str(json)?;
                match &checkpoint {
                    Self::Ordinal { v2 } => ensure!(
                        (0..=v2.through).contains(&v2.after_ordinal),
                        "invalid archive ordinal checkpoint"
                    ),
                    Self::Legacy { through, .. } => {
                        ensure!(*through >= 0, "invalid archive cutoff")
                    }
                    Self::Unfrozen { .. } => unreachable!(),
                }
                Ok(checkpoint)
            }
            after => Ok(Self::Unfrozen {
                after: after.unwrap_or_default().to_owned(),
            }),
        }
    }

    fn from_legacy(through: i64, after: String) -> Self {
        Self::Ordinal {
            v2: ArchiveCursor {
                through,
                after_ordinal: 0,
                legacy_after_id: (!after.is_empty()).then_some(after),
            },
        }
    }

    fn into_ordinal(self, db: &JobReads) -> Result<Self> {
        Ok(match self {
            Self::Ordinal { .. } => self,
            Self::Legacy { through, after } => Self::from_legacy(through, after),
            Self::Unfrozen { after } => Self::from_legacy(db.archive_end()?, after),
        })
    }

    fn after_game(self, game: ArchiveGame) -> Result<Self> {
        match self {
            Self::Ordinal { mut v2 } => {
                ensure!(
                    game.ordinal <= v2.through
                        && game.ordinal > v2.after_ordinal
                        && v2.includes_id(&game.id),
                    "sealed game is outside its archive checkpoint"
                );
                v2.after_ordinal = game.ordinal;
                Ok(Self::Ordinal { v2 })
            }
            Self::Legacy { through, after } => {
                ensure!(
                    game.ordinal <= through && game.id > after,
                    "sealed game is outside its legacy archive checkpoint"
                );
                // The old traversal completed every ID up to this game, regardless of ordinal.
                Ok(Self::from_legacy(through, game.id))
            }
            Self::Unfrozen { .. } => bail!("archive cutoff was not saved"),
        }
    }
}

enum ArchiveStep {
    Game(ArchiveGame),
    SkipTo(i64),
    Complete,
}

impl ArchiveCursor {
    fn includes_id(&self, id: &str) -> bool {
        self.legacy_after_id
            .as_deref()
            .is_none_or(|after| id > after)
    }

    fn next(&self, db: &JobReads, detector: Detector) -> Result<ArchiveStep> {
        let limit = if detector != Detector::Repertoire || self.legacy_after_id.is_some() {
            ARCHIVE_RESUME_PAGE
        } else {
            1
        };
        let page = db.archive_page(self.after_ordinal, self.through, limit)?;
        let last = page.last().map(|game| game.ordinal);
        for game in page {
            if self.includes_id(&game.id) && !db.cutoff_excluded(&game.id, detector)? {
                return Ok(ArchiveStep::Game(game));
            }
        }
        Ok(last.map_or(ArchiveStep::Complete, ArchiveStep::SkipTo))
    }
}

#[derive(Serialize, Deserialize)]
struct ProviderCursor {
    from: i64,
    through: i64,
    next: usize,
    windows: Option<Vec<providers::Window>>,
    recounted_rejected: Option<usize>,
}

impl ProviderCursor {
    fn encode(&self, deadline: Instant) -> Result<String> {
        let saved = serde_json::to_string(self)?;
        ensure!(saved.len() <= job_store::MAX_PROVIDER_CURSOR, "Provider inventory exceeds checkpoint byte limit");
        ensure!(Instant::now() < deadline, "Provider turn timed out.");
        Ok(saved)
    }

    fn freeze(&mut self, order: providers::InventoryOrder, windows: Vec<providers::Window>) {
        // A predecessor ordinal is safe only if rediscovery preserves order.
        if matches!(order, providers::InventoryOrder::Mutable) && self.next != 0 {
            self.next = 0;
            self.recounted_rejected = Some(0);
        }
        self.windows = Some(windows);
    }

    fn rejection_total(&self, completed: usize, rejected: usize) -> Result<usize> {
        self.recounted_rejected.unwrap_or(completed).checked_add(rejected)
            .filter(|&total| i64::try_from(total).is_ok())
            .context("saved provider rejection count exceeds storage limit")
    }

    fn advance(&mut self, completed: usize, rejected: usize) -> Result<usize> {
        let total = self.rejection_total(completed, rejected)?;
        self.next += 1;
        if self.recounted_rejected.is_some() {
            self.recounted_rejected = Some(total);
            Ok(0)
        } else {
            Ok(rejected)
        }
    }
}

fn provider_turn(
    db: &JobReads,
    writer: &Writer,
    feed: &Feed,
    staging: &Staging,
    job: &Job,
    provider: Provider,
    deadline: Instant,
) -> Result<()> {
    let user = job.username.to_ascii_lowercase();
    let id = job.id;
    let progress = db.provider_cursor(id)?;
    ensure!(progress.window_offset == job.window_offset && progress.window_rejected == job.window_rejected,
        "provider checkpoint changed");
    let upload = progress.upload.as_deref();
    ensure!(upload.is_some() || (job.window_offset == 0 && job.window_rejected == 0),
        "provider progress has no staged payload");
    // Each rejected record consumed at least one byte of this attachment.
    ensure!(job.window_rejected as u64 <= job.window_offset,
        "provider rejection count exceeds consumed bytes");
    let mut cursor = match progress.cursor.as_deref() {
        Some(json) => serde_json::from_str::<ProviderCursor>(json)?,
        None => {
            ensure!(upload.is_none(), "staged provider payload has no saved checkpoint");
            let previous = if job.operation == "new" {
                db.checkpoint(&job.provider, &user)?
            } else {
                None
            };
            let through = Utc::now().timestamp_millis();
            let from = match previous {
                Some(value) => value.saturating_sub(86_400_000),
                None => provider.first_date(feed, &user, deadline)?,
            };
            ProviderCursor {
                from,
                through,
                next: 0,
                windows: None,
                recounted_rejected: None,
            }
        }
    };
    ensure!(Instant::now() < deadline, "Provider turn timed out.");
    let total = cursor.rejection_total(progress.rejected, job.window_rejected)?;
    ensure!(cursor.windows.as_ref().is_none_or(|w| w.len() <= providers::MAX_WINDOWS),
        "Provider inventory exceeds window limit");
    if let Some(windows) = &cursor.windows {
        ensure!(cursor.next <= windows.len(), "saved provider checkpoint exceeds the window inventory");
    }
    if let Some(file) = upload {
        let window = cursor.windows.as_ref().and_then(|w| w.get(cursor.next))
            .context("staged provider payload has no current window")?;
        db.verify_provider_payload(id, file, &window.basis(), job.window_offset)?;
        let input = db.payload(file, deadline)?;
        if let Some((game, offset)) = providers::upload_record(input, job.window_offset, &job.username)? {
            let source = provider.source();
            return writer.background_until(deadline, move |db| {
                let checkpoint = |tx: &rusqlite::Transaction<'_>, rejected| {
                    progress.record(tx, offset, total, rejected)
                };
                if let Some(game) = game {
                    game_pipeline::archive_game(db, &game, source, id, checkpoint)
                } else {
                    let tx = db.transaction()?;
                    checkpoint(&tx, true)?;
                    tx.commit()?;
                    Ok(())
                }
            });
        }
    }
    if cursor.windows.is_none() {
        let windows = provider.windows(feed, &user, cursor.from, cursor.through, deadline)?;
        cursor.freeze(provider.inventory_order(), windows);
        let saved = cursor.encode(deadline)?;
        writer.background_until(deadline, move |db| {

            job_store::checkpoint_provider_window(db, &progress, &saved, None, 0)
        })?;
        return Ok(());
    }
    let windows = cursor
        .windows
        .as_ref()
        .context("provider inventory is missing")?;
    let Some(window) = windows.get(cursor.next) else {
        let provider = job.provider.clone();
        let checkpoint = (
            cursor.through,
            cursor.recounted_rejected.unwrap_or_default(),
        );
        return writer.background_until(deadline, move |db| {

            progress.finish(db, &provider, &user, checkpoint)
        });
    };
    if upload.is_none() {
        let file = staging.output_until(writer, id, Kind::Provider, &window.basis(), deadline, || {
            window.retrieve(feed, deadline)
        })?;
        if let Some(file) = file {
            let saved = cursor.encode(deadline)?;
            writer.background_until(deadline, move |db| {
                job_store::checkpoint_provider_window(db, &progress, &saved, Some(&file), 0)
            })?;
            return Ok(());
        }
    }
    let rejected = cursor.advance(progress.rejected, job.window_rejected)?;
    let saved = cursor.encode(deadline)?;
    writer.background_until(deadline, move |db| {

        job_store::checkpoint_provider_window(db, &progress, &saved, None, rejected)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::REPERTOIRE_VERSION;

    #[test]
    fn retained_v1_comparison_retry_applies_only_the_saved_mismatch_suffix() -> Result<()> {
        retained_comparison_mismatch_suffix(1, 0)
    }

    #[test]
    fn retained_v2_mismatch_seal_keeps_drill_projection() -> Result<()> {
        retained_comparison_mismatch_suffix(crate::scanner::REPERTOIRE_V2, 1)
    }

    fn retained_comparison_mismatch_suffix(version: i64, projected: usize) -> Result<()> {
        use crate::{Database, chess, game_payload_store, games, scanner};
        use rusqlite::{
            hooks::{AuthAction, AuthContext, Authorization},
            params,
        };

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained-comparison.sqlite3");
        let mut predecessor = Database::predecessor(&path, 88)?;
        let pgn =
            "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 2. Nf3 Nc6 1-0";
        let candidate =
            games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&predecessor, &candidate)? else {
            panic!("fixture game should be added");
        };
        let (mainline, color) = games::book_game(&predecessor, &game)?;
        let decisions = scanner::decisions(&mainline, color)?;
        let positions = [decisions[0].position.clone(), decisions[1].position.clone()];
        let encode = |ply: usize, position: &str, answer_version: &str, played: &str| {
            format!(
                "{}\n",
                serde_json::json!({"Repertoire":{
                    "ply":ply, "position":position, "repertoire":"saved-repertoire", "answer_version":answer_version, "played":played,
                }})
            )
        };
        let first = encode(0, &positions[0], "prior-answer", "e2e4");
        let tail = encode(2, &positions[1], "sealed-answer", "g1f3");
        let bytes = [first.as_bytes(), tail.as_bytes()].concat();

        predecessor.execute(
            "INSERT INTO jobs(provider,username,operation,status,detector_version)
             VALUES ('archive','','compare_new','running',?1)",
            [version],
        )?;
        let job = predecessor.last_insert_rowid();
        let file = "retained-repertoire";
        predecessor.execute(
            "INSERT INTO game_output_lease(job,kind,grandfathered) VALUES(?1,'detector',1)",
            [job],
        )?;
        predecessor.execute(
            "INSERT INTO job_games(job_id,game_id) VALUES(?1,?2)",
            params![job, game],
        )?;
        game_payload_store::reserve_output(
            &predecessor,
            job,
            file,
            &game,
            Kind::Detector,
            bytes.len(),
        )?;
        game_payload_store::append(&mut predecessor, file, 0, &bytes)?;
        game_pipeline::seal_detector(&mut predecessor, job, &game, file)?;
        let transaction = predecessor.transaction()?;
        transaction.execute(
            "INSERT INTO mismatches VALUES (?1,0,?2,'saved-repertoire','prior-answer','e2e4',?3)",
            params![game, positions[0], version],
        )?;
        transaction.execute(
            "UPDATE jobs SET status='failed',error='retained failure',window_offset=?2 WHERE id=?1",
            params![job, first.len()],
        )?;
        transaction.commit()?;
        drop(predecessor);

        Database::migrate_games(&path)?;
        let mut db = Database::open(&path)?;
        job_store::retry(&mut db, job)?;
        drop(db);
        let mut db = Database::open(&path)?;
        let resumed = job_store::next(&mut db, None, true)?.expect("retried retained comparison");
        assert_eq!(
            (resumed.id, resumed.window_offset),
            (job, first.len() as u64)
        );
        assert_eq!(
            job_store::detector_checkpoint(&db, job)?,
            (version, Some((game.clone(), file.into())))
        );
        assert_eq!(game_payload_store::read_chunk(&db, file, 0)?, bytes);

        let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
        if projected == 0 {
            read.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "games",
                    column_name: "game_ir",
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
        }
        let reads = JobReads::from_connection_for_test(read);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let _runtime = runtime.enter();
        let writer = Writer::start(db, None)?;
        let staging = Staging::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(reads.within_turn(deadline, || detector_turn(
            &reads,
            &writer,
            &staging,
            &resumed,
            Detector::Repertoire,
            false,
            deadline,
            &mut None,
        ))?);
        writer.close();

        let db = Database::read(&path)?;
        assert_eq!(job_store::detector_checkpoint(&db, job)?, (version, None));
        assert_eq!(
            db.query_row("SELECT window_offset FROM jobs WHERE id=?1", [job], |row| {
                row.get::<_, usize>(0)
            })?,
            bytes.len()
        );
        assert_eq!(
            db.query_row(
                "SELECT scanned FROM job_games WHERE job_id=?1 AND game_id=?2",
                params![job, game],
                |row| row.get::<_, i64>(0)
            )?,
            1
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM drill_game_misses", [], |row| row
                .get::<_, usize>(0))?,
            projected
        );
        let mut rows = db.prepare("SELECT ply,position_id,repertoire_id,answer_version,played_move,detector_version FROM mismatches WHERE game_id=?1 ORDER BY ply")?;
        let saved = rows
            .query_map([game], |row| {
                Ok((
                    row.get::<_, usize>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            saved,
            [
                (
                    0,
                    positions[0].clone(),
                    "saved-repertoire".into(),
                    "prior-answer".into(),
                    "e2e4".into(),
                    version
                ),
                (
                    2,
                    positions[1].clone(),
                    "saved-repertoire".into(),
                    "sealed-answer".into(),
                    "g1f3".into(),
                    version
                ),
            ]
        );
        assert_eq!(Detector::Repertoire.current_version(), REPERTOIRE_VERSION);
        Ok(())
    }

    #[test]
    fn accepted_archive_scan_keeps_its_detectors_through_schema_89_cutover() -> Result<()> {
        use crate::{Database, chess, games};

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("archive-scope.sqlite3");
        let predecessor = Database::predecessor(&database, crate::db::PREPARED_OPENING_SCHEMA)?;
        let pgn = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0";
        let game = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        assert!(matches!(games::accept_game(&predecessor, &game)?, games::Acceptance::Added(_)));
        // Schema 89 durably acknowledged the command before the worker created its lanes.
        predecessor.execute(
            "INSERT INTO jobs(provider,username,operation,game_payload_id,status)
             VALUES ('archive','','scan',NULL,'queued')",
            [],
        )?;
        let retained = predecessor.last_insert_rowid();
        drop(predecessor);
        Database::migrate_games(&database)?;
        let mut db = Database::init(&database)?;

        let request = || NewJob::Command(StartJob {
            provider: "archive".into(),
            operation: "scan".into(),
        });
        assert_eq!(job_store::start(&mut db, request(), &Admission::Enabled)?, retained);
        let job = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(job.id, retained);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let _runtime = runtime.enter();
        let read = JobReads::open(&database)?;
        let writer = Writer::start(db, None)?;
        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        let feed = Feed::new(shutdown);
        let staging = Staging::start(&database)?;
        let deadline = || Instant::now() + Duration::from_secs(8);
        let mut pacing = None;

        let verify = (|| {
            let lanes = |parent| -> Result<Vec<(String, i64)>> {
                let db = Database::read(&database)?;
                let mut rows = db.prepare(
                    "SELECT operation,detector_version,cursor FROM jobs WHERE parent_id=?1 ORDER BY id",
                )?;
                let saved = rows.query_map([parent], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))
                })?;
                saved.map(|row| {
                    let (operation, version, cursor) = row?;
                    let ArchiveCheckpoint::Ordinal { v2 } = ArchiveCheckpoint::decode(Some(&cursor))?
                        else { anyhow::bail!("Archive lane has no ordinal cutoff"); };
                    assert!(v2.through > 0 && v2.after_ordinal == 0);
                    Ok((operation, version))
                }).collect()
            };

            writer.background_until(deadline(), move |db| {
                db.execute_batch(&format!(
                    "CREATE TEMP TRIGGER stop_archive_expansion BEFORE INSERT ON jobs
                     WHEN NEW.parent_id={retained} AND NEW.operation='fork_all'
                     BEGIN SELECT RAISE(ABORT,'archive expansion fixture'); END;"
                ))?;
                Ok(())
            })?;
            let failure = run(&read, &writer, &feed, &staging, &job, deadline(), &mut pacing)
                .expect_err("The plan and the child inserts must commit together");
            assert!(format!("{failure:#}").contains("archive expansion fixture"));
            assert!(lanes(retained)?.is_empty());
            writer.background_until(deadline(), |db| {
                db.execute_batch("DROP TRIGGER stop_archive_expansion")?;
                Ok(())
            })?;
            run(&read, &writer, &feed, &staging, &job, deadline(), &mut pacing)?;
            let prior = [("compare_all", 2), ("capture_all", 1), ("fork_all", 1), ("mate_all", 1)];
            assert_eq!(lanes(retained)?, prior.map(|(operation, version)| (operation.to_owned(), version)));
            let fresh = writer.background_until(deadline(), move |db| {
                for _ in prior {
                    let lane = job_store::next(db, None, true)?.context("retained archive lane")?;
                    job_store::complete(db, lane.id, "archive", "", None)?;
                }
                job_store::start(db, request(), &Admission::Enabled)
            })?;
            assert_ne!(retained, fresh);
            let next = writer.background_until(deadline(), |db| {
                job_store::next(db, None, true)?.context("newly accepted archive scan")
            })?;
            assert_eq!(next.id, fresh);
            run(&read, &writer, &feed, &staging, &next, deadline(), &mut pacing)?;
            let expected = [
                ("compare_all", Detector::Repertoire.current_version()),
                ("mate_all", Detector::Mate.current_version()),
                ("simple_tactics_all", Detector::Simple.current_version()),
            ].into_iter().map(|(operation, version)| (operation.to_owned(), version)).collect::<Vec<_>>();
            assert_eq!(lanes(fresh)?, expected);
            Ok(())
        })();
        writer.close();
        verify
    }

    #[test]
    fn excluded_paced_seals_keep_the_four_observation_apply_budget() -> Result<()> {
        use crate::{Database,game_payload_store::{self,Kind}};
        let folder=tempfile::tempdir()?;
        let path=folder.path().join("sealed-budget");
        let mut db=Database::init(&path)?;
        let finding=Observation::Simple(crate::scanner::SimpleFinding{ply:0,position:"fixture".into(),fen:"fixture".into(),played:"e2e4".into(),legal:vec![],captures:vec![],forks:vec![],lines:vec![],exchange:None});
        let mut line=serde_json::to_vec(&finding)?;line.push(b'\n');
        let candidate = |extra: &str| {
            let pgn = format!("[White \"Learner\"]\n[Black \"Other\"]\n[Date \"2026.09.01\"]\n{extra}\n1. e4 e5 1-0");
            crate::games::archive_game(crate::chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")
        };
        let crate::games::Acceptance::Added(game) = crate::games::accept_game(&db, &candidate("")?)? else {
            panic!("expected a new game");
        };
        let version = Detector::Simple.current_version();
        db.execute("INSERT INTO jobs(provider,username,operation,status,tactic_detector,detector_version) VALUES('archive','','simple_tactics_new','running','simple',?1)",[version])?;
        let job=db.last_insert_rowid();
        db.execute("INSERT INTO job_games(job_id,game_id) VALUES(?1,?2)", rusqlite::params![job,game])?;
        game_payload_store::stage_fixture(&mut db,"old-batch",Kind::Detector,&line.repeat(9))?;
        game_pipeline::seal_detector(&mut db,job,&game,"old-batch")?;
        let claimed = job_store::next(&mut db, None, true)?.context("missing sealed detector")?;
        assert_eq!(claimed.id, job);
        let read=JobReads::open(&path)?;
        let deadline=Instant::now()+Duration::from_secs(5);
        let excluded = read.cutoff_excluded(&game, Detector::Simple)?;
        assert!(!excluded);
        let (findings, after, finished) = read_detector_batch(
            &read, "old-batch", 0, detector_batch_limit(Detector::Simple, false, excluded), deadline,
        )?;
        assert_eq!((findings.len(), after, finished), (9, (9 * line.len()) as u64, true));
        let batch = game_pipeline::DetectorBatch {
            job, detector: Detector::Simple, version, game: game.clone(), file: Some("old-batch".into()),
            before: 0, after, findings, finished, cursor: None, prefixes: Default::default(),
        };
        let audits = read.prepare_material_audits(&batch, deadline)?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        let _enter = runtime.enter();
        let writer = Writer::start(Database::open(&path)?, None)?;
        let enriched = candidate("[UTCDate \"2026.08.31\"]\n")?;
        writer.background_until(deadline, move |db| {
            db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES('pgn','Learner','upload','running')", [])?;
            let parent = db.last_insert_rowid();
            game_pipeline::archive_upload(db, &enriched, parent, 120)?;
            let upload = job_store::next(db, None, true)?.context("missing upload completion")?;
            assert_eq!(upload.id, parent);
            job_store::complete(db, parent, "pgn", "Learner", None)
        })?;
        assert!(read.cutoff_excluded(&game, Detector::Simple)?);
        let stale = writer.background_until(deadline, move |db| {
            game_pipeline::apply_prepared_detector(db, &batch, &audits)
        });
        assert!(matches!(stale, Err(ref error) if error.is::<crate::writer::Unavailable>() && turn_can_resume(error)),
            "ordinary apply must defer a newly excluded seal");
        let checkpoint = |db: &Connection| -> Result<(u64, usize)> {
            Ok(db.query_row("SELECT window_offset,(SELECT count(*) FROM game_tactic_cutoff_retired_seals WHERE job=?1)
                FROM jobs WHERE id=?1", [job], |r| Ok((r.get(0)?, r.get(1)?)))?)
        };
        assert_eq!(checkpoint(&db)?, (0, 0));
        assert_eq!(read.detector_checkpoint(job)?, (version, Some((game.clone(), "old-batch".into()))));
        yield_turn(&writer, deadline, job, None, 0)?;
        let retry = job_store::next(&mut db, None, true)?.context("missing deferred seal")?;
        assert_eq!(retry.id, job);
        assert!(read.within_turn(deadline, || detector_turn(
            &read, &writer, &Staging::default(), &retry, Detector::Simple, false, deadline, &mut None,
        ))?);
        writer.close();
        assert_eq!(checkpoint(&db)?, ((4 * line.len()) as u64, 1));
        let archived: String = db.query_row("SELECT observations FROM game_tactic_cutoff_retired_seals
            WHERE job=?1 AND before_offset=0 AND payload='old-batch'", [job], |r| r.get(0))?;
        assert_eq!(serde_json::from_str::<Vec<Observation>>(&archived)?.len(), 4);
        Ok(())
    }

    #[test]
    fn archive_comparison_waits_behind_foreground_with_its_checkpoint_intact() -> Result<()> {
        use crate::{Database, catalog, chess, games};
        use std::sync::mpsc;

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("archive-comparison.sqlite3");
        let mut db = Database::init(&database)?;
        let pgn = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n\n\
                   1. Nf3 Nf6 2. Ng1 Ng8 3. Nf3 Nf6 4. Ng1 Ng8 5. Nf3 Nf6 6. Ng1 Ng8 1/2-1/2";
        let candidate = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&db, &candidate)? else {
            bail!("fixture game was not accepted");
        };
        let repertoire = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Archive comparison".into(), color: "white".into(), start_at: 0,
            route: chess::parse_gap_pgn("1. d4 d5 *")?.main,
        }, None)?;
        let parent = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "archive".into(), operation: "scan".into() }),
            &Admission::Enabled,
        )?;
        // Keep the admitted archive plan addressed to the single comparator.
        db.execute("UPDATE jobs SET archive_scan_plan=?2 WHERE id=?1",
            (parent, serde_json::to_string(&[("compare_all", REPERTOIRE_VERSION)])?))?;

        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _enter = runtime.enter();
        let writer = Writer::start(Database::open(&database)?, None)?;
        let feed = Feed::new(writer.stopping());
        let staging = Staging::start(&database)?;
        let read = JobReads::open(&database)?;
        let deadline = || Instant::now() + Duration::from_secs(5);
        let run_job = |job: &Job| {
            let deadline = deadline();
            read.within_turn(deadline, || {
                run(&read, &writer, &feed, &staging, job, deadline, &mut None)
            })
        };

        let scan = job_store::next(&mut db, None, true)?.context("missing scan")?;
        assert_eq!(scan.id, parent);
        // Seed the admitted comparator lane through the real scan transaction.
        // Its separate paced expansion test exercises archive admission and
        // rollback; this fixture needs the committed scan before holding the
        // foreground writer during comparison.
        let cursor = read.within_turn(deadline(), || {
            ArchiveCheckpoint::decode(read.cursor(parent)?.as_deref())?.into_ordinal(&read)
        })?;
        let saved = serde_json::to_string(&cursor)?;
        let admissions = writer.background_until(deadline(), move |db| {
            let tx = db.transaction()?;
            let admissions = job_store::start_archive_scan(&tx, parent, &saved)?;
            tx.commit()?;
            Ok(admissions)
        })?;
        assert_eq!(admissions.scan_jobs, 1);
        assert!(db.query_row("SELECT archive_scan_plan IS NULL FROM jobs WHERE id=?1", [parent], |row| row.get::<_, bool>(0))?);
        let feeder = job_store::next(&mut db, None, true)?.context("missing archive feeder")?;
        assert_eq!(feeder.operation, "compare_all");
        run_job(&feeder)?;
        let comparison: i64 = db.query_row(
            "SELECT job_id FROM repertoire_feedback WHERE game_id=?1 AND repertoire_id=?2",
            (&game, &repertoire), |row| row.get(0),
        )?;
        let request = game_feedback::Request {
            dataset: crate::db::dataset(&db)?,
            revision: catalog::authored_reply_revision(&db, &repertoire)?,
            generation: Some(1),
        };
        let before_request = db.total_changes();
        game_feedback::request(&mut db, game_feedback::Pair { game: game.clone(), repertoire }, request, &Admission::Enabled)?;
        assert_eq!(db.total_changes(), before_request, "explicit request joins the accepted pair");
        assert!(job_store::claim(&mut db, None, true, false)?.is_none());

        let mut comparison_turn = || -> Result<Job> {
            let job = job_store::next(&mut db, None, true)?.context("missing comparison turn")?;
            if job.id == comparison {
                return Ok(job);
            }
            assert_eq!(job.id, feeder.id);
            run_job(&job)?;
            let job = job_store::next(&mut db, None, true)?.context("missing comparison behind feeder")?;
            assert_eq!(job.id, comparison);
            Ok(job)
        };
        let refuse_while_foreground_runs = |job: &Job| -> Result<()> {
            let (entered, started) = mpsc::channel();
            let (release, gate) = mpsc::channel();
            let blocking = writer.submit(false, move |_| {
                entered.send(())?;
                gate.recv_timeout(Duration::from_secs(2))?;
                Ok(())
            })?;
            started.recv_timeout(Duration::from_secs(1))
                .context("foreground hold never entered the writer")?;
            let foreground = writer.submit(false, move |db| {
                Ok(db.query_row("SELECT window_offset FROM jobs WHERE id=?1", [comparison], |r| r.get::<_, u64>(0))?)
            })?;
            let attempted = run_job(job);
            let _ = release.send(());
            let error = attempted.expect_err("archive comparison waited past its optional admission window");
            assert!(turn_can_resume(&error));
            runtime.block_on(blocking.wait())
                .context("paced turn did not return before the writer hold expired")?;
            assert_eq!(runtime.block_on(foreground.wait())?, job.window_offset);
            Ok(())
        };

        let fresh = comparison_turn()?;
        assert!(read.output_basis(comparison)?.is_none());
        refuse_while_foreground_runs(&fresh)?;
        assert!(read.output_basis(comparison)?.is_none());
        yield_turn(&writer, deadline(), comparison, None, 0)?;

        // Model a turn that reserved output and decoded its immutable report,
        // then lost writer admission before its reservation could be sized.
        let reserved = comparison_turn()?;
        let claim = read.feedback_claim(comparison)?;
        let (version, original) = read.detector_checkpoint(comparison)?;
        assert!(original.is_none());
        let report = read.feedback_plan(claim.pair, version, deadline())?;
        let payload = "one-pending-comparison";
        writer.background_until(deadline(), move |db| {
            crate::game_payload_store::reserve_output(db, comparison, payload, "1", Kind::Comparison, Kind::Comparison.limit())
        })?;
        staging.hold_worker_output_for_test(Kind::Comparison, comparison, payload.into(), report)?;
        refuse_while_foreground_runs(&reserved)?;
        let payload_state = |db: &Connection| -> Result<(String, usize, usize, i64)> {
            Ok(db.query_row(
                "SELECT id,size,written,state FROM game_payload WHERE output_job=?1",
                [comparison],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        };
        assert_eq!(payload_state(&Database::read(&database)?)?, (payload.into(), Kind::Comparison.limit(), 0, 0));
        assert_eq!(read.detector_checkpoint(comparison)?, (version, None));
        yield_turn(&writer, deadline(), comparison, None, 0)?;
        run_job(&comparison_turn()?)?;
        assert_eq!(read.detector_checkpoint(comparison)?, (version, Some((game, payload.into()))));

        run_job(&comparison_turn()?)?; // Accepted first bounded apply.
        let interrupted = comparison_turn()?;
        let seal = read.detector_checkpoint(comparison)?;
        let before = interrupted.window_offset;
        assert!(before > 0 && seal.1.is_some());
        refuse_while_foreground_runs(&interrupted)?;
        assert_eq!(read.detector_checkpoint(comparison)?, seal);

        yield_turn(&writer, deadline(), comparison, None, 0)?;
        let resumed = comparison_turn()?;
        assert_eq!(resumed.window_offset, before);
        run_job(&resumed)?;
        assert_eq!(db.query_row(
            "SELECT generation,completed_generation FROM repertoire_feedback WHERE job_id=?1",
            [comparison], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        )?, (1, 1));
        writer.close();
        Ok(())
    }

    #[test]
    fn retained_archive_cursor_and_completion_yield_to_the_foreground_writer() -> Result<()> {
        use crate::{Database, chess, games};
        use std::sync::mpsc;

        for frozen in [false, true] {
            let directory = tempfile::tempdir()?;
            let database = directory.path().join("archive-cursor.sqlite3");
            let mut db = Database::init(&database)?;
            let pgn = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0";
            let candidate = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
            let games::Acceptance::Added(game) = games::accept_game(&db, &candidate)? else {
                bail!("fixture game was not accepted");
            };
            let through = games::archive_end(&db)?;
            let prior = if frozen {
                serde_json::to_string(&ArchiveCheckpoint::Legacy { through, after: game.clone() })?
            } else {
                game.clone()
            };
            db.execute("INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','','scan','running')", [])?;
            let parent = db.last_insert_rowid();
            db.execute(
                "INSERT INTO jobs(provider,username,operation,status,parent_id,archive_scan_child,cursor)
                 VALUES ('archive','','capture_all','queued',?1,1,?2)",
                (parent, &prior),
            )?;
            let child = db.last_insert_rowid();
            let snapshot = |db: &Connection| -> Result<(String, String, u64, String)> {
                Ok(db.query_row(
                    "SELECT c.status,c.cursor,c.window_offset,p.status
                     FROM jobs c JOIN jobs p ON p.id=c.parent_id WHERE c.id=?1",
                    [child], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
                )?)
            };

            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
            let _enter = runtime.enter();
            let writer = Writer::start(Database::open(&database)?, None)?;
            let feed = Feed::new(writer.stopping());
            let staging = Staging::default();
            let read = JobReads::open(&database)?;
            let deadline = || Instant::now() + Duration::from_secs(5);
            let run_job = |job: &Job| {
                let deadline = deadline();
                read.within_turn(deadline, || {
                    run(&read, &writer, &feed, &staging, job, deadline, &mut None)
                })
            };

            for stage in ["legacy conversion", "ordinal skip", "completion"] {
                let job = job_store::next(&mut db, None, true)?.context("missing archive child")?;
                assert_eq!(job.id, child);
                let before = snapshot(&db)?;
                assert_eq!(before.3, "running");
                let (entered, started) = mpsc::channel();
                let (release, gate) = mpsc::channel();
                let foreground = writer.submit(false, move |_| {
                    entered.send(())?;
                    gate.recv_timeout(Duration::from_secs(2))?;
                    Ok(())
                })?;
                started.recv_timeout(Duration::from_secs(1)).with_context(|| format!("{stage}: foreground did not enter writer"))?;
                let attempt = run_job(&job);
                let requeue = settle_archive_turn(&writer, deadline(), ArchiveSettlement::Retry(child));
                let _ = release.send(());
                assert!(turn_can_resume(&attempt.expect_err(stage)));
                assert!(turn_can_resume(&requeue.expect_err("requeue used ordinary writer admission")));
                runtime.block_on(foreground.wait()).with_context(|| format!("{stage}: backfill did not yield before the hold expired"))?;
                assert_eq!(snapshot(&db)?, before);

                if stage == "legacy conversion" {
                    db.execute(
                        "INSERT INTO jobs(provider,username,operation,status)
                         VALUES ('lichess','first','new','queued'), ('lichess','second','new','queued')",
                        [],
                    )?;
                    let last_ordinary = db.last_insert_rowid();
                    writer.background_until(deadline(), move |db| {
                        db.execute_batch(&format!(
                            "CREATE TEMP TRIGGER refuse_archive_settlement BEFORE UPDATE OF status ON jobs
                             WHEN OLD.id={child} AND NEW.status='queued'
                             BEGIN SELECT RAISE(ABORT, 'defer archive settlement'); END;"
                        ))?;
                        Ok(())
                    })?;
                    let mut pending = Some(ArchiveSettlement::Retry(child));
                    let mut due = Instant::now();
                    let stop = writer.stopping();
                    let first = claim_worker_turn(
                        &writer, &stop, &staging, None, true, &mut pending, &mut due,
                    )?.context("archive settlement blocked the first ordinary claim")?;
                    assert_eq!(first.id, last_ordinary - 1);
                    assert!(pending.is_some());
                    assert_eq!(snapshot(&db)?, before);
                    writer.background_until(deadline(), |db| {
                        db.execute_batch("DROP TRIGGER refuse_archive_settlement")?;
                        Ok(())
                    })?;
                    due = Instant::now();
                    let second = claim_worker_turn(
                        &writer, &stop, &staging, None, true, &mut pending, &mut due,
                    )?.context("archive settlement blocked the second ordinary claim")?;
                    assert_eq!(second.id, last_ordinary);
                    assert!(pending.is_none(), "archive settlement waited for an empty ordinary queue");
                    assert_eq!(snapshot(&db)?, ("queued".into(), before.1.clone(), before.2, before.3.clone()));
                } else {
                    settle_archive_turn(&writer, deadline(), ArchiveSettlement::Retry(child))?;
                }
                let resumed = job_store::next(&mut db, None, true)?.context("missing retained archive child")?;
                assert_eq!(resumed.id, child);
                run_job(&resumed)?;
                let (status, cursor, offset, parent_status) = snapshot(&db)?;
                let ArchiveCheckpoint::Ordinal { v2 } = ArchiveCheckpoint::decode(Some(&cursor))? else {
                    bail!("{stage}: no ordinal checkpoint after retry");
                };
                assert_eq!(v2.through, through);
                assert_eq!(v2.legacy_after_id.as_deref(), Some(game.as_str()));
                assert_eq!(v2.after_ordinal, if stage == "legacy conversion" { 0 } else { through });
                assert_eq!(offset, 0);
                let terminal = stage == "completion";
                assert_eq!(status, if terminal { "done" } else { "queued" });
                assert_eq!(parent_status, if terminal { "done" } else { "running" });
            }
            writer.close();
        }
        Ok(())
    }

    #[test]
    fn archive_rotates_detector_capacity_after_each_game() -> Result<()> {
        use crate::{chess, game_payload_store, games};

        let material = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1/2-1/2\"]\n[SetUp \"1\"]\n[FEN \"4k3/8/8/n2n4/8/8/8/R2RK3 w - - 0 1\"]\n\n1. Ke2 1/2-1/2";
        let opening = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0";
        for (first, second, sealed) in [(material, opening, true), (opening, material, false)] {
            let directory = tempfile::tempdir()?;
            let database = directory.path().join("rotation.sqlite3");
            let mut db = crate::Database::predecessor(&database, crate::db::TACTIC_DETECTOR_SCHEMA)?;
            for pgn in [first, second] {
                let game = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
                assert!(matches!(games::accept_game(&db, &game)?, games::Acceptance::Added(_)));
            }
            assert!(job_store::next(&mut db, None, true)?.is_none());
            let parent = job_store::start(
                &mut db,
                NewJob::Command(StartJob { provider: "archive".into(), operation: "scan".into() }),
                &Admission::Enabled,
            )?;
            assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, parent);
            let through = games::archive_end(&db)?;
            let initial = serde_json::to_string(&ArchiveCheckpoint::Ordinal {
                v2: ArchiveCursor { through, after_ordinal: 0, legacy_after_id: None },
            })?;
            game_pipeline::start_scan(&mut db, parent, &initial)?;
            let comparison = job_store::next(&mut db, None, true)?.unwrap();
            assert_eq!(comparison.operation, "compare_all");
            job_store::complete(&mut db, comparison.id, "archive", "", None)?;
            let capture = job_store::next(&mut db, None, true)?.unwrap();
            assert_eq!(capture.operation, "capture_all");
            let capture_id = capture.id;

            let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
            let _runtime = runtime.enter();
            let writer = Writer::start(db, None)?;
            let read = JobReads::open(&database)?;
            let staging = Staging::start(&database)?;
            let mut pacing = None;
            let deadline = || Instant::now() + Duration::from_secs(5);
            assert!(detector_turn(
                &read, &writer, &staging, &capture, Detector::Capture, true, deadline(), &mut pacing,
            )?);
            assert_eq!(read.detector_checkpoint(capture_id)?.1.is_some(), sealed);
            if sealed {
                let apply = writer.background_until(deadline(), |db| {
                    Ok(job_store::next(db, None, true)?.unwrap())
                })?;
                assert_eq!(apply.id, capture_id);
                assert!(detector_turn(
                    &read, &writer, &staging, &apply, Detector::Capture, true, deadline(), &mut pacing,
                )?);
            }
            writer.background_until(deadline(), move |db| {
                assert!(!game_payload_store::output_available(db, "detector")?);
                assert!(crate::uploads::reclaim_payload(db, &[], 0)?);
                let sibling = job_store::next(db, None, true)?.unwrap();
                assert_eq!(sibling.operation, "fork_all");
                let checkpoint = job_store::cursor(db, capture_id)?.unwrap();
                let ArchiveCheckpoint::Ordinal { v2 } = ArchiveCheckpoint::decode(Some(&checkpoint))? else {
                    panic!("ordinal checkpoint");
                };
                assert!(v2.after_ordinal > 0 && v2.after_ordinal < v2.through);
                let captured: usize = db.query_row(
                    "SELECT count(*) FROM missed_captures", [], |row| row.get(0),
                )?;
                assert_eq!(captured, usize::from(sealed));
                Ok(())
            })?;
            writer.close();
        }
        Ok(())
    }

    fn sealed_maintenance_batch(db: &mut Connection) -> Result<game_pipeline::DetectorBatch> {
        use crate::{chess, games};

        let pgn = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n\
                   [FEN \"5k2/8/3K4/2Q5/8/8/8/8 b - - 0 1\"]\n\n1... Ke8 2. Kc6 1/2-1/2";
        let game = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(db, &game)?;
        let game_id = &game.game.id;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status)
             VALUES ('archive','','mate_audit','running')",
            [],
        )?;
        let job = db.last_insert_rowid();
        let bytes = game_pipeline::prepare_tactics(db, game_id, Detector::Mate,
            crate::scanner::MATE_VERSION, Instant::now() + GAME_TURN)?;
        let batch = game_pipeline::DetectorBatch {
            job,
            detector: Detector::Mate,
            version: 1,
            game: game_id.clone(),
            file: Some("mates".into()),
            before: 0,
            after: bytes.len() as u64,
            findings: serde_json::Deserializer::from_slice(&bytes)
                .into_iter()
                .collect::<std::result::Result<_, _>>()?,
            prefixes: Default::default(),
            finished: true,
            cursor: None,
        };
        assert_eq!(batch.findings.len(), 1);
        crate::game_payload_store::stage_fixture(db, "mates", Kind::Detector, &bytes)?;
        game_pipeline::seal_detector(db, job, game_id, "mates")?;
        Ok(batch)
    }

    #[test]
    fn collection_scan_worker_advances_mates_when_material_reuse_is_denied() -> Result<()> {
        use crate::{Database, chess, games};
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("collection-reuse-denied.sqlite3");
        let admit_game = |db: &Connection, moves: &str| -> Result<String> {
            let pgn = format!(
                r#"[White "Learner"]
[Date "2026.12.01"]
[Black "Other"]
[Result "1-0"]
[SetUp "1"]
[FEN "7k/5Q2/6K1/8/8/8/8/8 w - - 0 1"]

1. {moves} 1-0"#
            );
            let parsed = chess::parse_pgn(&pgn, false, 1)?.remove(0)?;
            let game = games::archive_game(parsed, "Learner")?;
            let games::Acceptance::Added(id) = games::accept_game(db, &game)? else {
                bail!("fixture game must be accepted");
            };
            Ok(id)
        };
        let mut predecessor = Database::predecessor(&path, crate::db::GAME_PUZZLE_COLLECTION_SCHEMA)?;
        let first_game = admit_game(&predecessor, "Qg7#")?;
        let cutoff = games::archive_end(&predecessor)?;
        predecessor.execute("UPDATE game_puzzle_archive SET through_ordinal=?1 WHERE singleton=1", [cutoff])?;
        let recent_game = admit_game(&predecessor, "Qe8#")?;
        let recent_ordinal = games::archive_end(&predecessor)?;
        assert!(recent_ordinal > cutoff);
        let tx = predecessor.transaction()?;
        job_store::advance_puzzle_intake(&tx)?;
        tx.commit()?;
        drop(predecessor);
        Database::migrate_games(&path)?;
        let db = Database::open(&path)?;

        let denied = Arc::new(AtomicUsize::new(0));
        let denied_turns = Arc::clone(&denied);
        let guarded = Database::open(&path)?;
        guarded.authorizer(Some(move |context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "game_puzzle_reuse_pending", .. } => {
                denied_turns.fetch_add(1, Ordering::Relaxed);
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _enter = runtime.enter();
        let (stopping, stop) = tokio::sync::watch::channel(false);
        let (writer, writer_thread) = Writer::start_joinable(guarded, None, stop.clone())?;
        let (staging, reclaim_thread) = Staging::start_joinable(&path, writer.clone(), stop.clone())?;
        let (ready, _observed) = tokio::sync::watch::channel(false);
        let runner = writer.clone();
        let task = runtime.spawn_blocking(move || worker(&path, runner, staging, stop, ready));
        let result = (|| -> Result<()> {
            let settled = |operation: &str, ordinal: i64| -> Result<bool> {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM jobs
                     WHERE operation=?1 AND status='done'
                       AND json_extract(cursor,'$.v2.through')=?2
                       AND json_extract(cursor,'$.v2.after_ordinal')=?2)",
                    (operation, ordinal), |row| row.get(0),
                )?)
            };
            let deadline = Instant::now() + Duration::from_secs(8);
            while !settled("collection_mate_all", cutoff)?
                || !settled("collection_mate_live", recent_ordinal)?
            {
                ensure!(Instant::now() < deadline, "archive and recent mate scans did not settle under denied material reuse");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(denied.load(Ordering::Relaxed) > 0, "the material reuse operation must reach its denied read");
            for game in [first_game, recent_game] {
                assert!(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM game_mate_findings WHERE game_id=?1 AND outcome='played')
                     AND NOT EXISTS(SELECT 1 FROM game_puzzle_collection WHERE game=?1 AND mate=1)",
                    [game], |row| row.get::<_, bool>(0),
                )?);
            }
            Ok(())
        })();
        stopping.send_replace(true);
        runtime.block_on(task)??;
        writer.close();
        reclaim_thread.join().expect("reclaim worker panicked")?;
        writer_thread.join().expect("writer panicked")?;
        result
    }

    #[test]
    fn ordinary_mate_checkpoint_commits_when_optional_collection_control_is_unavailable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = crate::Database::init(&dir.path().join("ordinary-mate.sqlite3"))?;
        let batch = sealed_maintenance_batch(&mut db)?;
        let Observation::Mate(finding) = &batch.findings[0] else { panic!("mate fixture") };
        let tx = db.transaction()?;
        crate::games::publish_fork_review(
            &tx, &batch.game, finding.ply, crate::chess::forks::ForkPiece::Knight, &finding.played,
        )?;
        crate::games::publish_better_capture(&tx, &batch.game, finding.ply, &finding.played)?;
        tx.commit()?;
        assert_eq!(job_store::claim(&mut db, None, true, true)?.unwrap().id, batch.job);
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Read { table_name: "game_puzzle_archive", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        game_pipeline::apply_detector(&mut db, &batch)?;
        assert_eq!(db.query_row("SELECT count(*) FROM game_mate_findings", [], |r| r.get::<_, i64>(0))?, 1);
        assert_eq!(db.query_row("SELECT count(*) FROM game_puzzle_collection", [], |r| r.get::<_, i64>(0))?, 1);
        assert_eq!(db.query_row("SELECT count(*) FROM game_fork_review", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM game_better_captures", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT status FROM jobs WHERE id=?1", [batch.job], |r| r.get::<_, String>(0))?, "queued");
        Ok(())
    }

    #[test]
    fn collection_mate_seal_and_shared_apply_need_no_material_audit_or_learning() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("collection-mate.sqlite3");
        let mut db = crate::Database::init(&path)?;
        let initial = sealed_maintenance_batch(&mut db)?;
        db.execute(
            "UPDATE jobs SET operation='collection_mate_all',archive_scan_child=1,
                cursor=?2 WHERE id=?1",
            (initial.job, serde_json::to_string(&ArchiveCheckpoint::from_legacy(
                crate::games::archive_end(&db)?, String::new(),
            ))?),
        )?;
        let mut guarded = crate::Database::open(&path)?;
        // SQLite prepares child-key checks when inserting a card. Keep those
        // constraints live while denying every policy read of the Study tables.
        guarded.execute_batch(
            "ALTER TABLE attempts RENAME TO constraint_attempts;
             ALTER TABLE learning RENAME TO constraint_learning;
             CREATE VIEW attempts AS SELECT * FROM constraint_attempts;
             CREATE VIEW learning AS SELECT * FROM constraint_learning;",
        )?;
        guarded.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "constraint_attempts" | "constraint_learning", column_name: "card_id" }
                if context.accessor.is_none() => Authorization::Allow,
            AuthAction::Read { table_name: "game_mate_audit" | "learning" | "attempts"
                | "constraint_attempts" | "constraint_learning", .. }
            | AuthAction::Insert { table_name: "constraint_attempts" | "constraint_learning" }
            | AuthAction::Update { table_name: "constraint_attempts" | "constraint_learning", .. }
            | AuthAction::Delete { table_name: "constraint_attempts" | "constraint_learning" } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(guarded.prepare("SELECT card_id FROM attempts").is_err());
        assert!(guarded.prepare("SELECT card_id FROM learning").is_err());
        let deadline = Instant::now() + GAME_TURN;
        assert!(game_pipeline::prepare_tactics(&guarded, &initial.game, Detector::Mate,
            initial.version, deadline).is_err(), "The ordinary producer would read retained audit state");
        let bytes = game_pipeline::prepare_collection_tactics(&guarded, &initial.game, Detector::Mate,
            initial.version, deadline).context("prepare retained mate collection")?;
        assert!(!bytes.is_empty());
        let job = job_store::claim(&mut guarded, None, true, true).context("claim retained mate collection")?.unwrap();
        assert_eq!(job.id, initial.job);
        let batch = game_pipeline::DetectorBatch {
            findings: serde_json::Deserializer::from_slice(&bytes).into_iter()
                .collect::<std::result::Result<_, _>>()?,
            cursor: Some("new checkpoint".into()),
            ..initial
        };
        let tx = guarded.transaction()?;
        game_pipeline::apply_detector_in(&tx, &batch, &game_pipeline::MaterialAudits::new()).context("apply retained mate collection")?;
        tx.commit()?;
        assert_eq!(db.query_row("SELECT count(*) FROM game_puzzle_collection", [], |row| row.get::<_, i64>(0))?, 1);
        assert_eq!(db.query_row("SELECT count(*) FROM game_mate_findings", [], |row| row.get::<_, i64>(0))?, 1);
        assert_eq!(db.query_row("SELECT count(*) FROM tactics", [], |row| row.get::<_, i64>(0))?, 1);
        assert_eq!(db.query_row("SELECT cursor FROM jobs WHERE id=?1", [job.id], |row| row.get::<_, String>(0))?, "new checkpoint");
        Ok(())
    }

    #[test]
    fn retained_mate_backfill_yields_to_writer_and_applies_without_queue() -> Result<()> {
        use crate::{Database, games, queue_store::{self, MaintenanceOrder}};
        use std::sync::mpsc;

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("mate-backfill.sqlite3");
        let mut db = Database::init(&database)?;
        let batch = sealed_maintenance_batch(&mut db)?;
        let cursor = serde_json::to_string(&ArchiveCheckpoint::Ordinal {
            v2: ArchiveCursor { through: games::archive_end(&db)?, after_ordinal: 0, legacy_after_id: None },
        })?;
        db.execute("UPDATE jobs SET operation='mate_backfill',cursor=?2 WHERE id=?1", (batch.job, &cursor))?;

        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _enter = runtime.enter();
        let writer = Writer::start(Database::open(&database)?, None)?;
        let staging = Staging::default();
        let read = JobReads::open(&database)?;
        let deadline = || Instant::now() + Duration::from_secs(5);
        let run_job = |job: &Job, pacing: &mut Option<Instant>| {
            let deadline = deadline();
            read.within_turn(deadline, || {
                detector_turn(&read, &writer, &staging, job, Detector::Mate, true, deadline, pacing)
            })
        };
        let checkpoint = |db: &Connection| -> Result<(String, Option<String>, u64, String)> {
            Ok(db.query_row(
                "SELECT status,game_payload_id,window_offset,cursor FROM jobs WHERE id=?1",
                [batch.job], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?)
        };
        let job = job_store::next(&mut db, None, true)?.context("missing retained mate backfill")?;
        assert_eq!(job.id, batch.job);
        assert!(job.archive_maintenance);
        let claimed = checkpoint(&db)?;

        let (entered, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let foreground = writer.submit(false, move |_| {
            entered.send(())?;
            gate.recv_timeout(Duration::from_secs(2))?;
            Ok(())
        })?;
        started.recv_timeout(Duration::from_secs(1)).context("foreground did not enter the writer")?;
        let mut pacing = None;
        let attempt = run_job(&job, &mut pacing);
        let _ = release.send(());
        let rejected = attempt.expect_err("mate backfill waited on the foreground writer");
        assert!(turn_can_resume(&rejected));
        runtime.block_on(foreground.wait()).context("backfill did not yield before the writer hold expired")?;
        assert_eq!(checkpoint(&db)?, claimed);
        assert!(pacing.is_none());

        yield_turn(&writer, deadline(), job.id, None, 0)?;
        let retry = job_store::next(&mut db, None, true)?.context("missing deferred backfill")?;
        assert!(matches!(queue_store::maintenance_order(&db, Utc::now().timestamp())?, MaintenanceOrder::Preparing));
        assert!(run_job(&retry, &mut pacing)?);
        assert!(pacing.is_some_and(|due| due > Instant::now()));
        let (_, seal, _, saved_cursor) = checkpoint(&db)?;
        assert!(seal.is_none());
        assert_ne!(saved_cursor, cursor);
        assert_eq!(db.query_row("SELECT count(*) FROM game_mate_cards", [], |row| row.get::<_, i64>(0))?, 1);
        // A required Study command can use the same database while the retained
        // job's next turn is held by the fixed cooldown.
        assert!(job_store::next(&mut db, None, false)?.is_none());
        let study_time = Utc::now().timestamp();
        let fen = crate::chess::fen(&crate::chess::position("")?);
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES ('required','tactic','Required','white',?1,'required',json_array('e2e4'))",
            [&fen],
        )?;
        db.execute("INSERT INTO learning VALUES('required',1,1,?1,?1)", [study_time-60])?;
        while !queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, study_time)?;
        let dataset = crate::db::dataset(&db)?;
        let next = crate::review::next_at(&mut db, crate::study::Next {
            dataset: Some(dataset.clone()), after: None,
        }, study_time)?.context("Study did not issue the due card during mate maintenance")?;
        assert_eq!(crate::study_store::test_attempt_card(&db, next.attempt)?, "required");
        crate::review::answer(&mut db, crate::study::AnswerIntentV1 {
            attempt: next.attempt, dataset, action: crate::study::AnswerAction::Play("e2e4".into()),
        })?;
        assert!(db.query_row("SELECT result IS NOT NULL FROM attempts WHERE id=?1",
            [next.attempt], |row| row.get::<_, bool>(0))?);
        writer.close();
        Ok(())
    }

    #[test]
    fn migrated_mate_recovery_restores_review_only_and_resumes() -> Result<()> {
        use crate::db::Database;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained.sqlite3");
        let mut db = Database::predecessor(&path, 93)?;
        let batch = sealed_maintenance_batch(&mut db)?;
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, batch.job);
        game_pipeline::apply_detector(&mut db, &batch)?;
        job_store::complete(&mut db, batch.job, "archive", "", None)?;
        db.execute("DELETE FROM missed_game_tactics", [])?;
        db.execute("INSERT INTO jobs(provider,username,operation,status,added)
                    VALUES('archive','','scan','done',17501)", [])?;
        let before = db.query_row(
            "SELECT (SELECT count(*) FROM tactics),(SELECT count(*) FROM learning),
                    (SELECT count(*) FROM attempts),(SELECT count(*) FROM game_mate_findings)",
            [], |row| Ok((row.get::<_, i64>(0)?,row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,row.get::<_, i64>(3)?)),
        )?;
        let rows = |db: &Connection, sql: &str| -> Result<Vec<Vec<rusqlite::types::Value>>> {
            let mut statement = db.prepare(sql)?;
            let columns = statement.column_count();
            let records = statement.query_map([], |row| (0..columns).map(|index| row.get(index)).collect())?;
            Ok(records.collect::<rusqlite::Result<_>>()?)
        };
        let jobs_sql = "SELECT * FROM jobs ORDER BY id";
        let clock_sql = "SELECT * FROM job_ready_clock";
        let before_jobs = rows(&db, jobs_sql)?;
        let before_clock = rows(&db, clock_sql)?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::open(&path)?;
        assert_eq!(rows(&db, jobs_sql)?, before_jobs);
        assert_eq!(rows(&db, clock_sql)?, before_clock);
        Database::migrate_games(&path)?;
        assert_eq!(rows(&db, jobs_sql)?, before_jobs);
        assert_eq!(rows(&db, clock_sql)?, before_clock);
        let status = serde_json::to_value(job_store::tactic_scan_progress(&db)?)?;
        assert_eq!(status["scan"], "previous");
        assert_eq!(status["recovery"], "queued");
        assert!(job_store::next(&mut db, None, true)?.is_none());
        // Exercise the real seed transaction twice. Archive writer admission
        // and deadline behavior are covered by the separate pacing tests.
        for _ in 0..2 {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            job_store::seed_mate_review_recovery(&tx)?;
            tx.commit()?;
        }
        assert_eq!(rows(&db, jobs_sql)?.len(), before_jobs.len() + 1);
        assert!(rows(&db, "SELECT * FROM mate_review_recovery_pending")?.is_empty());
        let job = job_store::next(&mut db, None, true)?.context("missing mate review recovery")?;
        let recovery = game_pipeline::prepare_mate_review_recovery(&db, job.id, Instant::now() + GAME_TURN)?;
        let tx = db.transaction()?;
        recovery.apply(&tx, job.id)?;
        tx.commit()?;

        // Resume the checkpoint after reopening and finish without publishing twice.
        drop(db);
        let mut db = Database::open(&path)?;
        let resumed = job_store::next(&mut db, None, true)?.context("missing recovery checkpoint")?;
        assert_eq!(resumed.id, job.id);
        let recovery = game_pipeline::prepare_mate_review_recovery(&db, resumed.id, Instant::now() + GAME_TURN)?;
        let tx = db.transaction()?;
        recovery.apply(&tx, resumed.id)?;
        tx.commit()?;
        // Recreate the earlier schema-94 candidate that had staged the job.
        Database::remove_opening_retry_fixture(&db)?;
        Database::remove_game_puzzle_fixture(&db)?;
        Database::remove_daily_queue_preferences_fixture(&db)?;
        db.execute_batch(
            "ALTER TABLE simple_game_tactic_work DROP COLUMN exchange_variations;
             ALTER TABLE simple_game_tactic_work DROP COLUMN exchange_step;
             ALTER TABLE simple_game_tactic_work DROP COLUMN exchange_progress;
             DROP TABLE game_review_exercise;
             DROP TABLE game_tactic_demonstrations;
             DROP TABLE game_tactic_reconciliation;
             DROP TABLE archived_review_only_game_tactics;
             DROP TABLE archived_game_puzzle_membership;
             DROP TABLE game_material_mate_facts;
             DROP TABLE catalog_game_material_verdicts;
             DROP TABLE game_material_review_verdicts;
             DROP TABLE game_material_mate_withdrawals;
             DROP TABLE mate_review_recovery_pending;
             PRAGMA user_version=94;",
        )?;
        Database::migrate_games(&path)?;
        assert_eq!(rows(&db, jobs_sql)?.len(), before_jobs.len() + 1);
        assert!(rows(&db, "SELECT * FROM mate_review_recovery_pending")?.is_empty());
        let dataset = crate::db::dataset(&db)?;
        let page = crate::games::missed_tactics::browse(&mut db, serde_json::from_value(
            serde_json::json!({"dataset": dataset})
        )?)?;
        let rows = serde_json::to_value(page)?;
        assert_eq!(rows["rows"].as_array().unwrap().len(), 1);
        assert_eq!(rows["rows"][0]["id"], batch.game);
        assert_eq!(rows["rows"][0]["played"], "d6c6");
        assert_eq!(serde_json::to_value(job_store::tactic_scan_progress(&db)?)?["recovery"], "done");
        assert_eq!(db.query_row(
            "SELECT (SELECT count(*) FROM tactics),(SELECT count(*) FROM learning),
                    (SELECT count(*) FROM attempts),(SELECT count(*) FROM game_mate_findings)",
            [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        )?, before);
        Ok(())
    }

    #[test]
    fn migrated_mate_recovery_rejects_illegal_archived_move_at_checkpoint() -> Result<()> {
        use crate::Database;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("retained-illegal-move.sqlite3");
        let mut db = Database::predecessor(&path, 93)?;
        let batch = sealed_maintenance_batch(&mut db)?;
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, batch.job);
        game_pipeline::apply_detector(&mut db, &batch)?;
        job_store::complete(&mut db, batch.job, "archive", "", None)?;
        db.execute("DELETE FROM missed_game_tactics", [])?;

        let mut ir: Vec<u8> = db.query_row("SELECT game_ir FROM games WHERE id=?1", [&batch.game], |row| row.get(0))?;
        // Zero only the last packed move. The stored root and first move stay valid.
        ir.last_chunk_mut::<2>().unwrap().fill(0);
        db.execute("UPDATE games SET game_ir=?2 WHERE id=?1", (&batch.game, ir))?;
        let (mainline, _) = crate::games::book_game(&db, &batch.game)?;
        assert_eq!(mainline.moves().collect::<Vec<_>>(), ["f8e8", "a1a1"]);
        drop(db);

        Database::migrate_games(&path)?;
        let db = Database::open(&path)?;
        // Isolate failure settlement of the predecessor recovery job from
        // independent collection admission while measuring the ready clock.
        db.execute("UPDATE game_puzzle_archive SET paused=1 WHERE singleton=1", [])?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status)
             VALUES ('pgn','','upload','queued')",
            [],
        )?;
        let upload = db.last_insert_rowid();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _enter = runtime.enter();
        let (stopping, stop) = tokio::sync::watch::channel(false);
        let (writer, writer_thread) = Writer::start_joinable(Database::open(&path)?, None, stop.clone())?;
        let clock = |db: &Connection| -> Result<i64> {
            Ok(db.query_row("SELECT last_order FROM job_ready_clock", [], |row| row.get(0))?)
        };
        let order_before_seed = clock(&db)?;
        // Fail after job insertion so the test observes rollback of both the
        // job and its ready-order trigger before the ordinary upload is claimed.
        let (attempted, seed_attempt) = std::sync::mpsc::channel();
        writer.background_until(Instant::now() + CLAIM_WAIT, move |db| {
            db.update_hook(Some(move |action, _: &str, table: &str, _| {
                if action == rusqlite::hooks::Action::SQLITE_INSERT && table == "jobs" {
                    let _ = attempted.send(());
                }
            }));
            db.execute_batch(
                "CREATE TEMP TRIGGER refuse_mate_seed BEFORE DELETE ON mate_review_recovery_pending
                 BEGIN SELECT RAISE(ABORT, 'refuse mate seed'); END;",
            )?;
            Ok(())
        })?;
        let (ready, mut observed) = tokio::sync::watch::channel(false);
        let runner = writer.clone();
        let task = runtime.spawn_blocking(move || worker(&path, runner, Staging::default(), stop, ready));
        let result = (|| -> Result<()> {
            runtime.block_on(async {
                tokio::time::timeout(CLAIM_WAIT, observed.wait_for(|ready| *ready)).await??;
                Ok::<_, anyhow::Error>(())
            })?;
            let wait_for_failed = |operation: &str| -> Result<()> {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM jobs WHERE operation=?1 AND status='failed')",
                    [operation], |row| row.get::<_, bool>(0),
                )? {
                    ensure!(Instant::now() < deadline, "{operation} was not processed");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(())
            };
            seed_attempt.recv_timeout(CLAIM_WAIT)?;
            wait_for_failed("upload")?;
            let upload_error: String = db.query_row(
                "SELECT error FROM jobs WHERE id=?1", [upload], |row| row.get(0),
            )?;
            ensure!(upload_error == "accepted PGN payload is missing", "ordinary upload did not advance");
            ensure!(clock(&db)? == order_before_seed, "failed seed changed the job clock");
            let progress = job_store::tactic_scan_progress(&db)?;
            ensure!(progress.recovery.as_deref() == Some("queued") && progress.scan == "missing");
            let seeded: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE operation='mate_review_recovery')",
                [], |row| row.get(0),
            )?;
            ensure!(!seeded, "failed seed left a recovery job");
            writer.background_until(Instant::now() + CLAIM_WAIT, |db| {
                db.execute_batch("DROP TRIGGER refuse_mate_seed")?;
                Ok(())
            })?;
            wait_for_failed("mate_review_recovery")?;
            Ok(())
        })();
        stopping.send_replace(true);
        runtime.block_on(task)??;
        writer.close();
        writer_thread.join().expect("writer panicked")?;
        result?;

        let (status, cursor, through, found, message): (String, Option<String>, String, i64, String) = db.query_row(
            "SELECT status,cursor,payload,found,error FROM jobs WHERE operation='mate_review_recovery'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )?;
        assert_eq!(status, "failed");
        assert_eq!(cursor, None);
        assert_eq!(through, serde_json::to_string(&(&batch.game, 1))?);
        assert_eq!(found, 0);
        assert_eq!(message, "Retained mate archived move is illegal");
        assert_eq!(db.query_row("SELECT count(*) FROM mate_review_recovery_pending", [], |row| row.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM missed_game_tactics", [], |row| row.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn tactic_scan_status_follows_only_current_tactic_lanes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = crate::Database::init(&directory.path().join("scan.sqlite3"))?;
        let scan = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "archive".into(), operation: "scan".into() }),
            &Admission::Enabled,
        )?;
        let state = |db: &Connection| -> Result<serde_json::Value> {
            Ok(serde_json::to_value(job_store::tactic_scan_progress(db)?)?["scan"].clone())
        };
        assert_eq!(state(&db)?, "scanning");
        let job = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(job.id, scan);
        game_pipeline::start_scan(&mut db, scan, "{}")?;
        db.execute("UPDATE jobs SET status='failed' WHERE parent_id=?1 AND operation='compare_all'", [scan])?;
        db.execute("UPDATE jobs SET status='failed' WHERE id=?1", [scan])?;
        assert_eq!(state(&db)?, "scanning");
        db.execute("UPDATE jobs SET status='done' WHERE parent_id=?1 AND operation IN ('mate_all','simple_tactics_all')", [scan])?;
        assert_eq!(state(&db)?, "scanned");
        db.execute("UPDATE jobs SET status='failed' WHERE parent_id=?1 AND operation='mate_all'", [scan])?;
        assert_eq!(state(&db)?, "failed");
        db.execute("UPDATE jobs SET detector_version=detector_version+1 WHERE parent_id=?1 AND operation='mate_all'", [scan])?;
        assert_eq!(state(&db)?, "previous");
        Ok(())
    }

    #[test]
    fn expired_and_stopping_staging_keep_the_admitted_job_recoverable() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("jobs.sqlite3");
        let mut db = crate::Database::init(&database)?;
        job_store::save_settings(&mut db, [("lichess".into(), "Learner".into())].into())?;
        let id = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "lichess".into(), operation: "all".into() }),
            &Admission::Enabled,
        )?;
        let job = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(job.id, id);
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        let _runtime = runtime.enter();
        let staging = Staging::start(&database)?;
        runtime.block_on(staging.wait_until_ready_for_test())?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (writer, worker) = Writer::start_joinable(db, None, stop)?;
        let expired = staging.output_until(&writer, id, Kind::Provider, "window", Instant::now(), || {
            panic!("expired staging fetched a provider body")
        })
            .err().expect("expired comparison was staged");
        assert!(turn_can_resume(&expired));
        let expired_open = JobReads::open(&database)?.payload("unopened", Instant::now())
            .err().expect("expired staged-file open proceeded");
        assert!(turn_can_resume(&expired_open));
        yield_turn(&writer, Instant::now() + CLAIM_WAIT, id, None, 0)?;
        let job = writer.background_until(Instant::now() + CLAIM_WAIT, |db| {
            job_store::next(db, None, true)
        })?.unwrap();
        assert_eq!(job.id, id);
        assert_eq!(job.window_offset, 0);

        shutdown.send_replace(true);
        let cancelled = staging.output_until(&writer, id, Kind::Provider, "window", Instant::now() + CLAIM_WAIT, || {
            panic!("stopping staging fetched a provider body")
        })
            .err().expect("shutdown detector was staged");
        assert!(turn_can_resume(&cancelled));
        writer.close();
        worker.join().expect("writer panicked")?;
        let mut db = crate::Database::init(&database)?;
        assert_eq!(job_store::recover_running(&mut db)?, 1);
        let job = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(job.id, id);
        assert_eq!(job.window_offset, 0);
        Ok(())
    }

    #[test]
    fn sqlite_busy_and_locked_feedback_claims_requeue_the_same_checkpoint() -> Result<()> {
        use crate::{catalog, chess, db::Database, games};
        use rusqlite::{ErrorCode, OpenFlags, params};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("feedback-contention.sqlite3");
        let mut db = Database::init(&path)?;
        db.pragma_update(None, "journal_mode", "DELETE")?;
        let pgn = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0";
        let candidate = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        let games::Acceptance::Added(game) = games::accept_game(&db, &candidate)? else {
            bail!("fixture game was not accepted");
        };
        let repertoire = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Contention".into(), color: "white".into(), start_at: 0,
            route: chess::parse_gap_pgn("1. d4 d5 *")?.main,
        }, None)?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status,detector_version)
             VALUES ('archive','','compare_game','queued',?1)",
            [REPERTOIRE_VERSION],
        )?;
        let id = db.last_insert_rowid();
        db.execute(
            "INSERT INTO repertoire_feedback(game_id,repertoire_id,job_id,generation) VALUES (?1,?2,?3,1)",
            params![game, repertoire, id],
        )?;
        ensure!(crate::game_payload_store::admit_output(&db, id, "comparison")?);
        let first = job_store::next(&mut db, None, true)?.context("missing comparison")?;
        let report = game_feedback::prepare(&db, game_feedback::Pair { game: game.clone(), repertoire },
            REPERTOIRE_VERSION, Instant::now() + CLAIM_WAIT)?;
        assert_eq!(first.id, id);
        crate::game_payload_store::reserve_output(&db, id, "report", "1", Kind::Comparison, report.len())?;
        crate::game_payload_store::append(&mut db, "report", 0, &report)?;
        game_pipeline::seal_detector(&mut db, id, &game, "report")?;

        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        let _runtime = runtime.enter();
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (writer, thread) = Writer::start_joinable(Database::open(&path)?, None, stop)?;
        let staging = Staging::default();
        for expected in [ErrorCode::DatabaseBusy, ErrorCode::DatabaseLocked] {
            let job = job_store::next(&mut db, None, true)?.context("missing retryable comparison")?;
            let (reader, blocker) = match expected {
                ErrorCode::DatabaseBusy => {
                    let reader = JobReads::open(&path)?;
                    let blocker = Database::open(&path)?;
                    blocker.execute_batch("BEGIN EXCLUSIVE")?;
                    (reader, blocker)
                }
                ErrorCode::DatabaseLocked => {
                    let shared = OpenFlags::SQLITE_OPEN_SHARED_CACHE;
                    let blocker = Connection::open_with_flags(&path, shared | OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                    let reader = Connection::open_with_flags(&path, shared | OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                    blocker.execute_batch("BEGIN IMMEDIATE")?;
                    blocker.execute("UPDATE repertoire_feedback SET generation=generation WHERE job_id=?1", [id])?;
                    (JobReads::from_connection_for_test(reader), blocker)
                }
                _ => unreachable!(),
            };
            let deadline = Instant::now() + CLAIM_WAIT;
            let error = reader.within_turn(deadline, || feedback_turn(&reader, &writer, &staging, &job, deadline))
                .unwrap_err();
            assert_eq!(error.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code), Some(expected));
            assert!(turn_can_resume(&error));
            blocker.execute_batch("ROLLBACK")?;
            yield_turn(&writer, Instant::now() + CLAIM_WAIT, job.id, None, 0)?;
            assert_eq!(
                db.query_row("SELECT status,game_payload_id,window_offset FROM jobs WHERE id=?1", [id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, u64>(2)?)))?,
                ("queued".into(), "report".into(), job.window_offset),
            );
            assert_eq!(game_feedback::claim(&db, id)?.generation, 1);
        }
        let job = job_store::next(&mut db, None, true)?.context("missing recovered comparison")?;
        let reader = JobReads::open(&path)?;
        let deadline = Instant::now() + CLAIM_WAIT;
        reader.within_turn(deadline, || feedback_turn(&reader, &writer, &staging, &job, deadline))?;
        assert_eq!(db.query_row("SELECT completed_generation FROM repertoire_feedback WHERE job_id=?1", [id],
            |row| row.get::<_, i64>(0))?, 1);
        shutdown.send_replace(true);
        writer.close();
        thread.join().expect("fixture writer panicked")?;
        Ok(())
    }

    #[test]
    fn predecessor_chesscom_cursor_reconciles_changed_window_inventory() -> Result<()> {
        let mut saved: ProviderCursor =
            serde_json::from_str(r#"{"from":0,"through":100,"next":1}"#)?;
        saved.freeze(
            Provider::named("chesscom").unwrap().inventory_order(),
            serde_json::from_str(r#"["inserted","original","last"]"#)?,
        );
        assert_eq!(saved.next, 0);
        assert_eq!(saved.advance(0, 2)?, 0);
        let mut restarted: ProviderCursor = serde_json::from_str(&serde_json::to_string(&saved)?)?;
        assert_eq!(
            serde_json::to_value(&restarted)?["windows"][restarted.next],
            "original"
        );
        assert_eq!(restarted.advance(0, 3)?, 0);
        assert_eq!(restarted.recounted_rejected, Some(5));
        let mut lichess: ProviderCursor =
            serde_json::from_str(r#"{"from":0,"through":100,"next":1}"#)?;
        lichess.freeze(
            Provider::named("lichess").unwrap().inventory_order(),
            serde_json::from_str(r#"["original","last"]"#)?,
        );
        assert_eq!(lichess.next, 1);
        assert_eq!(lichess.advance(0, 2)?, 2);
        Ok(())
    }

    #[test]
    fn inventory_recovery_uses_order_not_window_names() -> Result<()> {
        use providers::InventoryOrder::{Mutable, Stable};
        for first in ["https://chess.com/month", "https://lichess.org/month", "other"] {
            for (order, expected, recount) in [(Mutable, 0, Some(0)), (Stable, 1, None)] {
                let mut cursor: ProviderCursor =
                    serde_json::from_str(r#"{"from":0,"through":100,"next":1}"#)?;
                cursor.freeze(order, serde_json::from_value(serde_json::json!([first, "last"]))?);
                assert_eq!((cursor.next, cursor.recounted_rejected), (expected, recount));
            }
            let mut fresh: ProviderCursor =
                serde_json::from_str(r#"{"from":0,"through":100,"next":0}"#)?;
            fresh.freeze(Mutable, serde_json::from_value(serde_json::json!([first]))?);
            assert_eq!(fresh.advance(0, 2)?, 2);
            assert_eq!(fresh.recounted_rejected, None);
        }
        Ok(())
    }

    #[test]
    fn sync_window_rolls_to_the_next_study_day_before_midnight() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let tomorrow = day.succ_opt().unwrap();
        assert_eq!(daily_sync_day(day.and_hms_opt(23, 44, 59).unwrap()), day);
        assert_eq!(
            daily_sync_day(day.and_hms_opt(23, 45, 0).unwrap()),
            tomorrow
        );
        assert_eq!(
            daily_sync_day(tomorrow.and_hms_opt(8, 0, 0).unwrap()),
            tomorrow
        );
    }

    #[test]
    fn provider_inventory_limits_preserve_checkpoint() -> Result<()> {

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("empty-window.sqlite3");
        let mut db = crate::Database::init(&database)?;
        let cursor = serde_json::json!({
            "from":0,"through":1000,"next":1025,"windows":vec!["x"; 1025]
        });
        job_store::save_settings(&mut db, [("chesscom".into(), "Learner".into())].into())?;
        let id = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "chesscom".into(), operation: "new".into() }),
            &Admission::Enabled,
        )?;
        db.execute("UPDATE jobs SET cursor=?2 WHERE id=?1", rusqlite::params![id,cursor.to_string()])?;
        let job = job_store::next(&mut db, None, true)?.unwrap();
        let oversized = "a".repeat(job_store::MAX_PROVIDER_CURSOR + 1);
        let writes = db.total_changes();
        let expected = job_store::provider_cursor(&db, id)?;
        assert!(job_store::checkpoint_provider_window(&mut db, &expected, &oversized, None, 0).is_err());
        assert_eq!(db.total_changes(), writes);
        db.execute("UPDATE jobs SET cursor=?2 WHERE id=?1", rusqlite::params![id,oversized])?;
        assert!(job_store::provider_cursor(&db, id).is_err());
        db.execute("UPDATE jobs SET cursor=?2 WHERE id=?1", rusqlite::params![id,cursor.to_string()])?;
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _runtime = runtime.enter();
        let writer = Writer::start(db, None)?;
        let read = JobReads::open(&database)?;
        let staging = Staging::start(&database)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let feed = Feed::new(stop);
        let deadline = Instant::now() + Duration::from_secs(3);
        let result = provider_turn(&read, &writer, &feed, &staging, &job, Provider::named(&job.provider).unwrap(), deadline);
        assert!(matches!(result, Err(ref e) if e.to_string().contains("inventory exceeds")), "{result:?}");
        assert_eq!(read.cursor(id)?.unwrap(), cursor.to_string());
        assert!(read.checkpoint("chesscom", "learner")?.is_none());
        let lichess = Provider::named("lichess").unwrap();
        assert!(lichess.windows(&feed, "learner", 0, 4_000_000_000_000, deadline).is_err());
        Ok(())
    }

    #[test]
    fn provider_fixture_reads_fragmented_headers() -> Result<()> {
        use std::{io::Write, net::{TcpListener, TcpStream}};
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let mut client = TcpStream::connect(listener.local_addr()?)?;
        client.write_all(b"GET /empty ")?;
        let finish = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            client.write_all(b"HTTP/1.1\r\nHost: localhost\r\n\r\n")
        });
        let request = fixture_get(listener, Instant::now() + Duration::from_secs(3), b"GET /empty ");
        let sent = finish.join().expect("fixture client panicked");
        request?;
        sent?;
        Ok(())
    }

    fn fixture_get(
        listener: std::net::TcpListener,
        deadline: Instant,
        prefix: &[u8],
    ) -> Result<std::net::TcpStream> {
        let mut request = loop {
            match listener.accept() {
                Ok((request, _)) => break request,
                Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                    std::thread::sleep(Duration::from_millis(5)),
                Err(error) => return Err(error.into()),
            }
        };
        // macOS inherits the listener's nonblocking mode. Honor the remaining
        // read timeout even when the client sends its headers in fragments.
        request.set_nonblocking(false)?;
        let mut bytes = [0; 4096];
        let mut used = 0;
        while !bytes[..used].windows(4).any(|w| w == b"\r\n\r\n") {
            ensure!(used < bytes.len(), "provider request headers too large");
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "provider request timed out");
            request.set_read_timeout(Some(remaining))?;
            let count = request.read(&mut bytes[used..])?;
            ensure!(count > 0, "incomplete provider request");
            used += count;
        }
        ensure!(bytes[..used].starts_with(prefix));
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "provider response timed out");
        request.set_write_timeout(Some(remaining))?;
        Ok(request)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn local_upload_survives_provider_client_failure() -> Result<()> {
        use axum::extract::FromRef;
        use crate::application::{Runtime, UploadGames};
        use tokio::sync::watch;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("local-upload.sqlite3");
        let mut db = crate::Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        job_store::save_settings(&mut db, [("lichess".into(), "Learner".into())].into())?;
        let reader = crate::Database::read(&path)?;
        let writer = Writer::start(db, None)?;
        let staging = Staging::start(&path)?;
        staging.wait_until_ready_for_test().await?;
        let (ready, mut observed) = watch::channel(false);
        let (stopping, stop) = watch::channel(false);
        let app = std::sync::Arc::new(
            Runtime::new(path.clone(), writer.clone(), Some(staging.clone())).with_games_worker(observed.clone()),
        );
        let upload = UploadGames::from_ref(&app);
        let body = axum::body::Bytes::from(serde_json::to_vec(&serde_json::json!({
            "dataset":dataset, "request":"aaaaaaaa-0000-4000-8000-000000000006",
            "username":"Learner",
            "pgn":"[White \"Learner\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0",
        }))?);
        let submit = || upload.upload_games(body.clone(), Instant::now() + Duration::from_secs(5));
        let runner = writer.clone();
        let task = tokio::task::spawn_blocking(move || {
            providers::CLIENT_FAILURES.set(Some(0));
            let outcome = worker(&path, runner, staging, stop, ready);
            (outcome, providers::CLIENT_FAILURES.take())
        });
        let result = async {
            tokio::time::timeout(Duration::from_secs(5), observed.wait_for(|ready| *ready)).await??;
            let admission = Admission::Worker(observed.clone());
            let remote = writer.foreground(move |db| job_store::start(
                db, NewJob::Command(StartJob { provider: "lichess".into(), operation: "all".into() }),
                &admission,
            )).await?;
            let wait_for = |id, status: &'static str| {
                let reader = &reader;
                async move {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !reader.query_row("SELECT status=?2 FROM jobs WHERE id=?1", (id, status),
                        |row| row.get::<_, bool>(0))? {
                        ensure!(Instant::now() < deadline, "job {id} did not reach {status}");
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Ok::<_, anyhow::Error>(())
                }
            };
            wait_for(remote, "failed").await?;
            ensure!(reader.query_row(
                "SELECT error='injected provider client failure' AND cursor IS NULL FROM jobs WHERE id=?1",
                [remote], |r| r.get::<_, bool>(0),
            )?, "provider failed away from the original checkpoint");
            let receipt = submit().await.map_err(|error| error.0)?.0;
            wait_for(receipt["id"].as_i64().context("upload job")?, "done").await?;
            ensure!(reader.query_row("SELECT count(*) FROM games", [], |r| r.get::<_, i64>(0))? == 1);
            Ok::<_, anyhow::Error>(receipt)
        }.await;
        stopping.send_replace(true);
        let (outcome, failures) = task.await?;
        outcome?;
        let receipt = result?;
        assert_eq!(failures, Some(1));
        assert!(Admission::Worker(observed).check().is_err());
        assert_eq!(submit().await.map_err(|error| error.0)?.0, receipt);
        writer.close();
        Ok(())
    }

    #[test]
    fn provider_client_failure_retries_same_window() -> Result<()> {
        use std::{io::Write, net::TcpListener};
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _entered = runtime.enter();
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let window: providers::Window = serde_json::from_value(serde_json::json!(
            format!("http://{}/window", listener.local_addr()?)
        ))?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        providers::CLIENT_FAILURES.set(Some(0));
        let feed = Feed::new(stop);
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(window.retrieve(&feed, Instant::now()).is_err());
        assert_eq!(providers::CLIENT_FAILURES.get(), Some(0));
        shutdown.send_replace(true);
        assert!(window.retrieve(&feed, deadline).unwrap_err().is::<providers::Stopping>());
        assert_eq!(providers::CLIENT_FAILURES.get(), Some(0));
        shutdown.send_replace(false);
        assert_eq!(window.retrieve(&feed, deadline).unwrap_err().to_string(), "injected provider client failure");
        assert_eq!(providers::CLIENT_FAILURES.take(), Some(1));
        let server = std::thread::spawn(move || -> Result<()> {
            let mut request = fixture_get(listener, deadline, b"GET /window ")?;
            request.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\npgn")?;
            Ok(())
        });
        assert_eq!(window.retrieve(&feed, deadline)?, b"pgn");
        server.join().expect("fixture provider panicked")?;
        Ok(())
    }

    #[test]
    fn empty_provider_window_advances_only_the_saved_cursor() -> Result<()> {
        use std::{io::Write, net::TcpListener};
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("empty-window.sqlite3");
        let mut db = crate::Database::init(&database)?;
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let mut cursor = serde_json::json!({
            "from":0,"through":1000,"next":0,"recounted_rejected":null,
            "windows":[format!("http://{address}/empty"), "another-window"]
        });
        job_store::save_settings(&mut db, [("chesscom".into(), "Learner".into())].into())?;
        let id = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "chesscom".into(), operation: "new".into() }),
            &Admission::Enabled,
        )?;
        db.execute("UPDATE jobs SET cursor=?2 WHERE id=?1", rusqlite::params![id,cursor.to_string()])?;
        let job = job_store::next(&mut db, None, true)?.unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _runtime = runtime.enter();
        let writer = Writer::start(db, None)?;
        let read = JobReads::open(&database)?;
        let staging = Staging::start(&database)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let feed = Feed::new(stop);
        let deadline = Instant::now() + Duration::from_secs(3);
        let server = std::thread::spawn(move || -> Result<()> {
            let mut request = fixture_get(listener, deadline, b"GET /empty ")?;
            request.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n \r\n")?;
            Ok(())
        });
        provider_turn(&read, &writer, &feed, &staging, &job, Provider::named(&job.provider).unwrap(), deadline)?;
        server.join().expect("fixture provider panicked")?;
        cursor["next"] = serde_json::json!(1);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&read.cursor(id)?.unwrap())?, cursor);
        assert!(read.upload(id)?.is_none());
        assert!(read.checkpoint("chesscom", "learner")?.is_none());
        let db = crate::Database::read(&database)?;
        assert_eq!(db.query_row("SELECT count(*) FROM games", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn provider_capacity_precedes_download_and_manual_pressure_cannot_take_worker_slot() -> Result<()> {
        for recount in [false, true] {
            provider_rejection_limit(recount, Record::Conflict)?;
            provider_rejection_limit(recount, Record::Invalid)?;
            provider_rejection_limit(recount, Record::New)?;
            provider_rejection_limit(recount, Record::Duplicate)?;
        }
        provider_checkpoint_progress()?;
        migrated_provider_recovery()?;
        staged_provider_recovery(true)?;
        staged_provider_recovery(false)
    }

    #[derive(Debug, Clone, Copy)]
    enum Record { Invalid, Conflict, New, Duplicate }

    fn provider_rejection_limit(recount: bool, record: Record) -> Result<()> {
        use crate::game_payload_store;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("rejection-limit.sqlite3");
        let mut db = crate::Database::init(&database)?;
        job_store::save_settings(&mut db, [("lichess".into(), "Learner".into())].into())?;
        let id = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "lichess".into(), operation: "all".into() }),
            &Admission::Enabled,
        )?;
        let normal = "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n";
        let incoming = match record {
            Record::Invalid => format!("[Variant \"Atomic\"]\n{normal}"),
            Record::Conflict => normal.replace("1-0", "0-1"),
            Record::New | Record::Duplicate => normal.to_owned(),
        };
        let pgn = incoming.as_bytes();
        let prior_games = if matches!(record, Record::Duplicate | Record::Conflict) {
            let seed = providers::upload_record(std::io::Cursor::new(normal), 0, "Learner")?.unwrap().0.unwrap();
            assert!(matches!(crate::games::accept_game(&db, &seed)?, crate::games::Acceptance::Added(_)));
            let candidate = providers::upload_record(std::io::Cursor::new(pgn), 0, "Learner")?.unwrap().0.unwrap();
            let tx = db.transaction()?;
            let decision = crate::games::accept_game(&tx, &candidate)?;
            assert!(matches!((record, decision),
                (Record::Conflict, crate::games::Acceptance::ConflictingOutcome)
                | (Record::Duplicate, crate::games::Acceptance::Existing(_))));
            tx.rollback()?;
            1
        } else { 0 };
        let basis = blake3::hash(b"first").to_hex().to_string();
        game_payload_store::reserve_output(&db, id, "staged", &basis, Kind::Provider, pgn.len())?;
        game_payload_store::append(&mut db, "staged", 0, pgn)?;
        let checkpoint = move |count: i64| serde_json::json!({
            "from":0,"through":1000,"next":0,"windows":["first"],
            "recounted_rejected":recount.then_some(count)
        }).to_string();
        db.execute(
            "UPDATE jobs SET cursor=?2,game_payload_id='staged',rejected=?3 WHERE id=?1",
            rusqlite::params![id, checkpoint(i64::MAX), i64::MAX],
        )?;
        let job = job_store::next(&mut db, None, true)?.unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _runtime = runtime.enter();
        let writer = Writer::start(db, None)?;
        let read = JobReads::open(&database)?;
        let staging = Staging::start(&database)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let feed = Feed::new(stop);
        let turn = |job: &Job| provider_turn(&read, &writer, &feed, &staging, job,
            Provider::named(&job.provider).unwrap(), Instant::now() + CLAIM_WAIT);
        let db = crate::Database::read(&database)?;
        let counts = || db.query_row(
            "SELECT rejected,window_rejected,window_offset,(SELECT count(*) FROM games) FROM jobs WHERE id=?1",
            [id], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,u64>(2)?,r.get::<_,i64>(3)?)),
        );
        let limit = |count: i64| writer.background_until(Instant::now() + CLAIM_WAIT, move |db| {
            db.execute("UPDATE jobs SET cursor=?2,rejected=?3 WHERE id=?1",
                rusqlite::params![id, checkpoint(count), if recount { i64::MAX } else { count }])?;
            Ok(())
        });
        let result = turn(&job);
        if matches!(record, Record::New | Record::Duplicate) {
            result?;
            assert_eq!(counts()?, (i64::MAX,0,pgn.len() as u64,1));
            let accepted: (i64, i64) = db.query_row(
                "SELECT added,existing FROM jobs WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(accepted, if prior_games == 0 { (1,0) } else { (0,1) });
            return Ok(());
        }
        assert_eq!(counts()?, (i64::MAX,0,0,prior_games), "advanced overflowing {record:?}, recount={recount}");
        assert!(result.unwrap_err().to_string().contains("rejection count exceeds"));
        assert_eq!(read.upload(id)?.as_deref(), Some("staged"));
        assert_eq!(read.cursor(id)?, Some(checkpoint(i64::MAX)));
        limit(i64::MAX - 1)?;
        let stale = read.provider_cursor(id)?;
        limit(i64::MAX)?;
        writer.background_until(Instant::now() + CLAIM_WAIT, move |db| {
            let changed = |result: Result<()>| {
                assert!(result.unwrap_err().to_string().contains("provider checkpoint changed"));
            };
            let tx = db.transaction()?;
            changed(stale.record(&tx, 1, i64::MAX as usize - 1, true));
            tx.rollback()?;
            changed(job_store::checkpoint_provider_window(db, &stale, "changed", None, 0));
            changed(stale.finish(db, "lichess", "learner", (1000, 0)));
            let fresh = "[White \"Learner\"]\n[Date \"2026.12.02\"]\n[Black \"Other\"]\n\n1. d4 d5 1-0\n";
            let game = providers::upload_record(std::io::Cursor::new(fresh), 0, "Learner")?.unwrap().0.unwrap();
            changed(game_pipeline::archive_game(db, &game, Provider::named("lichess").unwrap().source(),
                id, |tx, rejected| stale.record(tx, 1, i64::MAX as usize - 1, rejected)));
            assert_eq!(db.query_row("SELECT count(*) FROM job_games WHERE job_id=?1", [id],
                |row| row.get::<_, i64>(0))?, 0);
            Ok(())
        })?;
        assert_eq!(counts()?, (i64::MAX,0,0,prior_games));
        assert!(read.checkpoint("lichess", "learner")?.is_none());
        assert_eq!(read.upload(id)?.as_deref(), Some("staged"));
        assert_eq!(read.cursor(id)?, Some(checkpoint(i64::MAX)));
        limit(i64::MAX - 1)?;
        turn(&job)?;
        let next = || writer.background_until(Instant::now() + CLAIM_WAIT, |db| {
            Ok(job_store::next(db, None, true)?.unwrap())
        });
        let eof = next()?;
        assert_eq!((eof.id, eof.window_rejected), (id,1));
        assert!(eof.window_offset > 0);
        limit(i64::MAX)?;
        assert!(turn(&eof).unwrap_err().to_string().contains("rejection count exceeds"));
        assert_eq!(counts()?, (i64::MAX,1,eof.window_offset,prior_games));
        assert_eq!(read.upload(id)?.as_deref(), Some("staged"));
        assert_eq!(read.cursor(id)?, Some(checkpoint(i64::MAX)));
        limit(i64::MAX - 1)?;
        turn(&eof)?;
        assert_eq!(counts()?, (i64::MAX,0,0,prior_games));
        assert!(read.upload(id)?.is_none());
        let saved: ProviderCursor = serde_json::from_str(&read.cursor(id)?.unwrap())?;
        assert_eq!(saved.next, 1);
        assert_eq!(saved.recounted_rejected, recount.then_some(i64::MAX as usize));
        turn(&next()?)?;
        assert_eq!(counts()?, (i64::MAX,0,0,prior_games));
        assert_eq!(read.checkpoint("lichess", "learner")?, Some(1000));
        Ok(())
    }

    fn provider_checkpoint_progress() -> Result<()> {
        use crate::game_payload_store;
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _runtime = runtime.enter();
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let feed = Feed::new(stop);
        let pgn = b"[White \"Learner\"]\n[Black \"Other\"]\n\n1. e4 e5 1-0\n";
        let size = pgn.len();
        let mut advanced = Vec::new();
        for (case, attached, offset, rejected, recount) in [
            ("detached offset", false, 1, 0, None),
            ("detached rejections", false, 0, 1, None),
            ("beyond EOF", true, size + 1, 0, None),
            ("rejection without bytes", true, 0, 1, None),
            ("recount overflow", true, size, 1, Some(i64::MAX as usize)),
            ("native recount overflow", true, size, 1, Some(usize::MAX)),
            ("exact EOF", true, size, 1, Some(2)),
        ] {
            let directory = tempfile::tempdir()?;
            let database = directory.path().join("progress.sqlite3");
            let mut db = crate::Database::init(&database)?;
            job_store::save_settings(&mut db, [("lichess".into(), "Learner".into())].into())?;
            let id = job_store::start(
                &mut db,
                NewJob::Command(StartJob { provider: "lichess".into(), operation: "all".into() }),
                &Admission::Enabled,
            )?;
            let file = attached.then_some("staged");
            if let Some(file) = file {
                let basis = blake3::hash(b"first").to_hex().to_string();
                game_payload_store::reserve_output(&db, id, file, &basis, Kind::Provider, size)?;
                game_payload_store::append(&mut db, file, 0, pgn)?;
            }
            let cursor = serde_json::json!({
                "from":0,"through":1000,"next":usize::from(!attached),
                "windows":["first"],"recounted_rejected":recount
            });
            db.execute(
                "UPDATE jobs SET cursor=?2,game_payload_id=?3,window_offset=?4,window_rejected=?5 WHERE id=?1",
                rusqlite::params![id, cursor.to_string(), file, offset, rejected],
            )?;
            let job = job_store::next(&mut db, None, true)?.unwrap();
            let writer = Writer::start(db, None)?;
            let read = JobReads::open(&database)?;
            let staging = Staging::start(&database)?;
            let result = provider_turn(&read, &writer, &feed, &staging, &job,
                Provider::named(&job.provider).unwrap(), Instant::now() + CLAIM_WAIT);
            if case != "exact EOF" && result.is_ok() {
                advanced.push(case);
                continue;
            }
            let db = crate::Database::read(&database)?;
            let progress: (usize, usize, usize) = db.query_row(
                "SELECT window_offset,window_rejected,(SELECT count(*) FROM games) FROM jobs WHERE id=?1",
                [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let saved: serde_json::Value = serde_json::from_str(&read.cursor(id)?.unwrap())?;
            assert!(read.checkpoint("lichess", "learner")?.is_none());
            if case == "exact EOF" {
                result?;
                assert_eq!(progress, (0,0,0));
                assert!(read.upload(id)?.is_none());
                assert_eq!(saved["next"], 1);
                assert_eq!(saved["recounted_rejected"], 3);
            } else {
                assert_eq!(progress, (offset,rejected,0), "{case}");
                assert_eq!(read.upload(id)?.as_deref(), file);
                assert_eq!(saved, cursor);
            }
        }
        assert!(advanced.is_empty(), "advanced malformed checkpoints: {advanced:?}");
        Ok(())
    }

    fn migrated_provider_recovery() -> Result<()> {
        use crate::Database;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("retained-provider.sqlite3");
        let uploads = database.with_extension("uploads");
        std::fs::create_dir(&uploads)?;
        let name = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let pgn = b"[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n";
        std::fs::write(uploads.join(name), pgn)?;
        let old = Database::predecessor(&database, 81)?;
        old.execute(
            "INSERT INTO jobs(id,provider,username,operation,status,cursor,upload_file)
             VALUES (21,'lichess','Learner','all','queued',?1,?2)",
            [r#"{"from":0,"through":1000,"next":0,"windows":["first"]}"#, name],
        )?;
        drop(old);
        Database::migrate_games(&database)?;
        let mut db = Database::init(&database)?;
        let job = job_store::next(&mut db, None, true)?.unwrap();
        assert_eq!(job.id, 21);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _runtime = runtime.enter();
        let writer = Writer::start(db, None)?;
        let read = JobReads::open(&database)?;
        let staging = Staging::start(&database)?;
        let (_shutdown, stop) = tokio::sync::watch::channel(false);
        let feed = Feed::new(stop);
        provider_turn(&read, &writer, &feed, &staging, &job, Provider::named(&job.provider).unwrap(), Instant::now() + CLAIM_WAIT)?;
        let db = Database::read(&database)?;
        assert_eq!(db.query_row("SELECT added FROM jobs WHERE id=21", [], |r| r.get::<_, i64>(0))?, 1);
        Ok(())
    }

    fn staged_provider_recovery(rejected: bool) -> Result<()> {
        use crate::game_payload_store;
        use std::{io::Write, net::TcpListener};
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("provider-quota.sqlite3");
        let mut db = crate::Database::init(&database)?;
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let cursor = serde_json::json!({
            "from":0,"through":1000,"next":0,"windows":[format!("http://{address}/pgn")]
        });
        job_store::save_settings(&mut db, [("lichess".into(), "Learner".into())].into())?;
        let id = job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "lichess".into(), operation: "all".into() }),
            &Admission::Enabled,
        )?;
        assert!(job_store::start(
            &mut db,
            NewJob::Command(StartJob { provider: "lichess".into(), operation: "new".into() }),
            &Admission::Enabled,
        ).unwrap_err().is::<crate::uploads::Unavailable>());
        db.execute("UPDATE jobs SET cursor=?2 WHERE id=?1", rusqlite::params![id,cursor.to_string()])?;
        let job = job_store::next(&mut db, None, true)?.unwrap();
        for (i, mib) in [64, 64, 63].into_iter().enumerate() {
            game_payload_store::reserve(&db, &format!("manual-{i}"), Kind::Pgn, mib * 1024 * 1024, i64::MAX)?;
        }
        assert!(game_payload_store::reserve(&db, "manual-extra", Kind::Pgn, 1, i64::MAX).unwrap_err().is::<crate::uploads::Unavailable>());
        game_payload_store::reserve_output(&db, id, "occupied", "old-window", Kind::Provider, Kind::Provider.limit())?;
        game_payload_store::retire_output(&db, id, "occupied")?;
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let _runtime = runtime.enter();
        let writer = Writer::start(db, None)?;
        let read = JobReads::open(&database)?;
        let staging = Staging::start(&database)?;
        let (_feed_shutdown, feed_stop) = tokio::sync::watch::channel(false);
        let feed = Feed::new(feed_stop);
        let provider = Provider::named(&job.provider).unwrap();
        for _ in 0..2 {
            let failed = provider_turn(&read, &writer, &feed, &staging, &job, provider, Instant::now() + CLAIM_WAIT);
            assert!(failed.unwrap_err().is::<crate::uploads::Unavailable>());
            assert!(listener.accept().unwrap_err().kind() == ErrorKind::WouldBlock);
        }
        writer.background_until(Instant::now() + CLAIM_WAIT, |db| {
            assert!(crate::uploads::reclaim_payload(db, &[], 0)?);
            Ok(())
        })?;
        let held_outputs = writer.background_until(Instant::now() + CLAIM_WAIT, |db| {
            let mut outputs = Vec::new();
            for (kind, operation, payload, bytes) in [
                (Kind::Detector, "capture_new", "paused-detector", vec![b'd'; game_payload_store::CHUNK + 1]),
                (Kind::Comparison, "compare_game", "paused-comparison", b"report".to_vec()),
            ] {
                db.execute(
                    "INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','',?1,'running')",
                    [operation],
                )?;
                let job = db.last_insert_rowid();
                ensure!(game_payload_store::admit_output(db, job, kind.name())?);
                game_payload_store::reserve_output(db, job, payload, "paused", kind, bytes.len())?;
                if matches!(kind, Kind::Detector) {
                    game_payload_store::append(db, payload, 0, &bytes[..game_payload_store::CHUNK])?;
                }
                outputs.push((kind, job, payload.to_owned(), bytes));
            }
            Ok(outputs)
        })?;
        let held_jobs: Vec<_> = held_outputs.iter().map(|(_, job, id, _)| (*job, id.clone())).collect();
        for (kind, job, payload, bytes) in held_outputs {
            staging.hold_worker_output_for_test(kind, job, payload, bytes)?;
        }
        let server = std::thread::spawn(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut request = fixture_get(listener, deadline, b"GET /pgn ")?;
            let pgn = b"[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n";
            let pgn = if rejected {
                [b"[Variant \"Atomic\"]\n".as_slice(), pgn].concat()
            } else {
                pgn.to_vec()
            };
            write!(request, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", pgn.len())?;
            request.write_all(&pgn)?;
            Ok(())
        });
        provider_turn(&read, &writer, &feed, &staging, &job, provider, Instant::now() + Duration::from_secs(3))?;
        server.join().expect("fixture provider panicked")?;
        let recovered = writer.background_until(Instant::now() + CLAIM_WAIT, |db| {
            Ok(job_store::next(db, None, true)?.unwrap())
        })?;
        assert_eq!(recovered.id, job.id);
        let payload = read.upload(job.id)?.unwrap();
        assert_eq!(recovered.window_offset, 0);
        let original = read.cursor(id)?.unwrap();
        let mut terminal = cursor.clone();
        terminal["next"] = serde_json::json!(1);
        let mut mismatched = cursor.clone();
        mismatched["windows"][0] = serde_json::json!("different-window");
        let mut unfrozen = cursor.clone();
        unfrozen["windows"] = serde_json::Value::Null;
        let oversized = serde_json::json!({
            "from":0,"through":1000,"next":0,"windows":vec!["x"; 1025]
        });
        for (corruption, reason) in [
            (oversized, "inventory exceeds"),
            (terminal, "no current window"),
            (mismatched, "payload does not match"),
            (unfrozen, "no current window"),
        ] {
            let invalid = corruption.to_string();
            writer.background_until(Instant::now() + CLAIM_WAIT, move |db| {
                db.execute("UPDATE jobs SET cursor=?2 WHERE id=?1", rusqlite::params![id, invalid])?;
                Ok(())
            })?;
            let failed = provider_turn(&read, &writer, &feed, &staging, &recovered, provider, Instant::now() + CLAIM_WAIT);
            let observed = crate::Database::read(&database)?;
            assert_eq!(observed.query_row(
                "SELECT window_offset,added,window_rejected,(SELECT count(*) FROM games) FROM jobs WHERE id=?1",
                [id], |r| Ok((r.get::<_,i64>(0)?, r.get::<_,i64>(1)?, r.get::<_,i64>(2)?, r.get::<_,i64>(3)?)),
            )?, (0,0,0,0), "{reason} advanced a staged game");
            assert!(matches!(failed, Err(ref e) if e.to_string().contains(reason)));
            assert_eq!(read.upload(id)?.as_deref(), Some(payload.as_str()));
            assert_eq!(serde_json::from_str::<serde_json::Value>(&read.cursor(id)?.unwrap())?, corruption);
        }
        writer.background_until(Instant::now() + CLAIM_WAIT, move |db| {
            db.execute("UPDATE jobs SET cursor=?2 WHERE id=?1", rusqlite::params![id, original])?;
            Ok(())
        })?;
        provider_turn(&read, &writer, &feed, &staging, &recovered, provider, Instant::now() + CLAIM_WAIT)?;
        let db = crate::Database::read(&database)?;
        let (saved, offset, added): (String, usize, usize) = db.query_row(
            "SELECT game_payload_id,window_offset,added FROM jobs WHERE id=?1",
            [job.id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(saved, payload);
        let basis: String = db.query_row(
            "SELECT output_basis FROM game_payload WHERE id=?1", [&payload], |row| row.get(0),
        )?;
        let prior_url = cursor["windows"][0].as_str().unwrap();
        assert_eq!(basis, blake3::hash(prior_url.as_bytes()).to_hex().to_string());
        assert!(offset > 0);
        if rejected {
            assert_eq!(added, 0);
            assert_eq!(db.query_row("SELECT window_rejected FROM jobs WHERE id=?1", [id], |r| r.get::<_,i64>(0))?, 1);
            for (job, _) in &held_jobs {
                staging.forget_worker_output(*job);
            }
            return Ok(());
        }
        assert_eq!(added, 1);
        let source: String = db.query_row(
            "SELECT source FROM game_import_details", [], |row| row.get(0),
        )?;
        assert_eq!(source, "lichess");
        assert_eq!(
            game_payload_store::read_chunk(&db, "paused-detector", 0)?,
            vec![b'd'; game_payload_store::CHUNK]
        );
        for (job, _) in &held_jobs {
            staging.forget_worker_output(*job);
        }
        writer.background_until(Instant::now() + CLAIM_WAIT, move |db| {
            for (job, payload) in held_jobs {
                game_payload_store::retire_output(db, job, &payload)?;
                job_store::complete(db, job, "archive", "", None)?;
                assert!(crate::uploads::reclaim_payload(db, &[], 0)?);
            }
            Ok(())
        })?;
        let (detector_job, comparison_job) = writer.background_until(Instant::now() + CLAIM_WAIT, |db| {
            let detector = job_store::next(db, None, true)?.context("missing deferred detector")?;
            let detector = if job_store::scan_detector(&detector.operation).is_some_and(|(role, _)| role == Detector::Repertoire) {
                job_store::next(db, None, true)?.context("missing producing detector")?
            } else {
                detector
            };
            db.execute(
                "INSERT INTO jobs(provider,username,operation,status) VALUES ('archive','','compare_game','running')",
                [],
            )?;
            let comparison = db.last_insert_rowid();
            ensure!(game_payload_store::admit_output(db, comparison, "comparison")?);
            Ok((detector.id, comparison))
        })?;
        let detector = staging.output_until(&writer, detector_job, Kind::Detector, "game", Instant::now() + CLAIM_WAIT, || Ok(b"detector fixture".to_vec()))?.unwrap();
        let comparison = staging.output_until(&writer, comparison_job, Kind::Comparison, "generation", Instant::now() + CLAIM_WAIT, || Ok(b"comparison fixture".to_vec()))?.unwrap();
        assert_eq!(game_payload_store::read_chunk(&db, &detector, 0)?, b"detector fixture");
        assert_eq!(game_payload_store::read_chunk(&db, &comparison, 0)?, b"comparison fixture");
        let slots: (usize, usize, usize) = db.query_row(
            "SELECT provider_files,detector_files,comparison_files FROM game_payload_quota",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(slots, (1, 1, 1));
        Ok(())
    }

}
