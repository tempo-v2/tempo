use crate::{
    game_feedback, game_pipeline,
    job_store::{self, ARCHIVE_RESUME_PAGE, ArchiveGame, FailedTurn, Job},
    providers::{self, Feed, Provider},
    queue_store::{self, MaintenanceOrder, ReadyGeneration},
    scanner::{self, Detector, Observation, REPERTOIRE_VERSION},
    uploads::Staging,
    writer::Writer,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use rusqlite::{Connection, TransactionBehavior::Immediate};
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom},
    path::Path,
    time::{Duration, Instant},
};

mod reads;
pub(crate) use crate::job_store::{
    Admission, JobView, NewJob, StartJob, WorkerUnavailable, valid_user,
};
use reads::JobReads;
const GAME_TURN: Duration = Duration::from_secs(60);
const CLAIM_WAIT: Duration = Duration::from_secs(2);
const DAILY_SYNC_POLL: Duration = Duration::from_secs(60);
const MAINTENANCE_PROBE: Duration = Duration::from_millis(250);
const STUDY_OFFER: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Default)]
struct MateMaintenance {
    offered: Option<(ReadyGeneration, Instant)>,
    probe_at: Option<Instant>,
}

impl MateMaintenance {
    fn wait(self, now: Instant) -> Option<Duration> {
        self.probe_at
            .filter(|deadline| *deadline > now)
            .map(|deadline| deadline.duration_since(now))
    }

    fn admit(&mut self, now: Instant, ready: MaintenanceOrder) -> bool {
        let generation = match ready {
            MaintenanceOrder::Preparing => {
                self.offered = None;
                self.probe_at = Some(now + MAINTENANCE_PROBE);
                return false;
            }
            MaintenanceOrder::NoTacticOffer => {
                *self = Self::default();
                return true;
            }
            MaintenanceOrder::Offer(generation) => generation,
        };
        let deadline = self
            .offered
            .filter(|(prior, _)| *prior == generation)
            .map_or(now + STUDY_OFFER, |(_, deadline)| deadline);
        if now >= deadline {
            *self = Self::default();
            return true;
        }
        self.offered = Some((generation, deadline));
        self.probe_at = Some(deadline);
        false
    }
}

/// The optional Catalog batch can invalidate Queue's required order. Sample its
/// owner within the very transaction that would apply the sealed checkpoint.
fn apply_mate_maintenance(
    db: &mut Connection,
    batch: &game_pipeline::DetectorBatch,
    mut pacing: MateMaintenance,
    now: Instant,
    study_time: i64,
) -> Result<MateMaintenance> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let ready = queue_store::maintenance_order(&tx, study_time)?;
    if pacing.admit(now, ready) {
        game_pipeline::apply_detector_in(&tx, batch)?;
    } else {
        job_store::yield_turn(&tx, batch.job, None, 0)?;
    }
    tx.commit()?;
    Ok(pacing)
}

fn daily_sync_day(now: NaiveDateTime) -> NaiveDate {
    let cutoff = NaiveTime::from_hms_opt(23, 45, 0).unwrap();
    if now.time() >= cutoff {
        now.date().succ_opt().unwrap_or(now.date())
    } else {
        now.date()
    }
}

pub fn worker(
    path: &Path,
    writer: Writer,
    staging: Staging,
    shutdown: tokio::sync::watch::Receiver<bool>,
    ready: tokio::sync::watch::Sender<bool>,
) -> Result<()> {
    let db = JobReads::open(path)?;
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
    let feed = Feed::new(shutdown.clone())?;
    ready.send_replace(true);
    let mut failed: Option<FailedTurn> = None;
    let mut mate_maintenance = MateMaintenance::default();
    let mut next_sync_check = Instant::now();
    while !*shutdown.borrow() {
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
        let prior = failed.clone();
        let allow_mate_maintenance = mate_maintenance.wait(Instant::now()).is_none();
        let admission_deadline = Instant::now() + CLAIM_WAIT;
        match writer.recovery_until(admission_deadline, &shutdown, move |db| {
            job_store::next(db, prior.as_ref(), allow_mate_maintenance)
        }) {
            Ok(Some(job)) => {
                let deadline = Instant::now() + GAME_TURN;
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
                // Temporary staging pressure leaves the existing job at its
                // committed checkpoint. Rotate so a cleanup never owns the runner.
                let result = match result {
                    Err(error) if error.is::<crate::uploads::Unavailable>() => {
                        if *shutdown.borrow() {
                            return Ok(());
                        }
                        let turned =
                            yield_turn(&writer, Instant::now() + CLAIM_WAIT, job.id, None, 0);
                        sleep(Duration::from_millis(100));
                        turned
                    }
                    // Only the in-flight fetch was cancelled. The durable job
                    // remains at its committed checkpoint for recover_running.
                    Err(error) if error.is::<providers::Stopping>() => return Ok(()),
                    result => result,
                };
                failed = result.err().map(|error| {
                    eprintln!(
                        "Games job {} failed at its last checkpoint: {error:#}",
                        job.id
                    );
                    FailedTurn {
                        job_id: job.id,
                        message: error.to_string(),
                    }
                });
            }
            Ok(None) => {
                failed = None;
                if let Some(wait) = mate_maintenance.wait(Instant::now()) {
                    sleep(wait);
                } else if allow_mate_maintenance {
                    sleep(Duration::from_secs(1));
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
    mate_maintenance: &mut MateMaintenance,
) -> Result<bool> {
    let id = job.id;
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
                yield_turn(
                    writer,
                    deadline,
                    id,
                    Some(serde_json::to_string(&saved)?),
                    0,
                )?;
                return Ok(true);
            }
            legacy @ ArchiveCheckpoint::Legacy { .. } if sealed.is_none() => {
                let saved = legacy.into_ordinal(db)?;
                yield_turn(
                    writer,
                    deadline,
                    id,
                    Some(serde_json::to_string(&saved)?),
                    0,
                )?;
                return Ok(true);
            }
            cursor => cursor,
        };
        Some(cursor)
    } else {
        None
    };
    if let Some((game, file)) = sealed {
        let (findings, after, finished) = read_detector_batch(
            staging,
            &file,
            job.window_offset,
            game_pipeline::max_findings_per_apply(detector),
            deadline,
        )?;
        let release = finished
            .then(|| staging.reserve_release(&file))
            .transpose()?;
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
        if matches!(job.operation.as_str(), "mate_audit" | "mate_backfill")
            && !batch.findings.is_empty()
        {
            let pacing = *mate_maintenance;
            *mate_maintenance = writer.background_until(deadline, move |db| {
                let _release = &release;
                apply_mate_maintenance(db, &batch, pacing, Instant::now(), Utc::now().timestamp())
            })?;
        } else {
            writer.background_until(deadline, move |db| {
                let _release = &release;
                game_pipeline::apply_detector(db, &batch)
            })?;
        }
        return Ok(true);
    }
    let (game, next_cursor) = match cursor {
        Some(ArchiveCheckpoint::Ordinal { mut v2 }) => match v2.next(db)? {
            ArchiveStep::Game(game) => {
                v2.after_ordinal = game.ordinal;
                (Some(game.id), Some(ArchiveCheckpoint::Ordinal { v2 }))
            }
            ArchiveStep::SkipTo(ordinal) => {
                v2.after_ordinal = ordinal;
                let saved = serde_json::to_string(&ArchiveCheckpoint::Ordinal { v2 })?;
                yield_turn(writer, deadline, id, Some(saved), 0)?;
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
                db.pending_game(id)?
            };
            (game, None)
        }
    };
    let Some(game) = game else { return Ok(false) };
    let next_cursor = next_cursor
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    if detector == Detector::Repertoire {
        writer.background_until(deadline, move |db| {
            game_pipeline::feed_feedback(db, id, &game, next_cursor.as_deref())
        })?;
        return Ok(true);
    }
    let bytes = if detector == Detector::Mate {
        ensure!(
            version == Detector::Mate.current_version(),
            "unsupported mate detector version"
        );
        db.mate_plan(&game, deadline)?
    } else {
        db.capture_plan(&game, scanner::tactic_program(detector, version)?, deadline)?
    };
    if bytes.is_empty() {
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
        writer.background_until(deadline, move |db| {
            game_pipeline::apply_detector(db, &batch)
        })?;
        return Ok(true);
    }
    let staged = staging.worker(&bytes)?;
    writer.background_until(deadline, move |db| {
        game_pipeline::seal_detector(db, id, &game, staged.id())
    })?;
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
        version == REPERTOIRE_VERSION,
        "unsupported repertoire comparator version"
    );
    let Some((game, file)) = sealed else {
        let game = claim.pair.game.clone();
        let bytes = db.feedback_plan(claim.pair, deadline)?;
        let staged = staging.worker(&bytes)?;
        return writer.background_until(deadline, move |db| {
            game_pipeline::seal_detector(db, id, &game, staged.id())
        });
    };
    ensure!(game == claim.pair.game, "sealed comparison game changed");
    let batch = match staging.open(&file, deadline) {
        Ok(input) => {
            let mut bytes = Vec::new();
            input
                .take((game_feedback::MAX_REPORT_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .context("Could not read the sealed comparison. Retry to resume it.")?;
            db.decode_feedback(
                id,
                claim,
                file.clone(),
                job.window_offset.try_into()?,
                bytes,
            )
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|cause| cause.kind() == ErrorKind::NotFound) =>
        {
            Err(error)
        }
        Err(error) => {
            return Err(error.context("Could not open the sealed comparison. Retry to resume it."));
        }
    };
    let batch = match batch {
        Ok(batch) => batch,
        Err(error) => {
            let release = staging.reserve_release(&file)?;
            writer.background_until(deadline, move |db| {
                let _release = &release;
                game_feedback::clear_damaged_checkpoint(db, id, &file)
            })?;
            return Err(
                error.context("Could not read the saved comparison. Retry to recompute it.")
            );
        }
    };
    let release = batch
        .finished()
        .then(|| staging.reserve_release(&file))
        .transpose()?;
    writer.background_until(deadline, move |db| {
        let _release = &release;
        game_feedback::apply(db, &batch)
    })
}

fn read_detector_batch(
    staging: &Staging,
    file: &str,
    offset: u64,
    limit: usize,
    deadline: Instant,
) -> Result<(Vec<Observation>, u64, bool)> {
    let mut input = BufReader::new(staging.open(file, deadline)?);
    input.seek(SeekFrom::Start(offset))?;
    let mut findings = Vec::with_capacity(limit);
    let mut after = offset;
    let mut line = Vec::new();
    for _ in 0..limit {
        line.clear();
        let read = (&mut input).take(64 * 1024).read_until(b'\n', &mut line)?;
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
    mate_maintenance: &mut MateMaintenance,
) -> Result<()> {
    let id = job.id;
    let mut upload_file = None;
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
            let Some(upload) = upload else {
                let pgn = db.inline_upload(id)?.context("PGN is missing")?;
                ensure!(Instant::now() < deadline, "Games turn timed out.");
                let staged = staging.manual(&pgn)?;
                return writer.background_until(deadline, move |db| {
                    job_store::stage_inline_upload(db, id, staged.id())?;
                    Ok(())
                });
            };
            let record =
                providers::upload_record(staging.open(&upload, deadline)?, offset, &job.username)?;
            let replay = job.replay_upload;
            match record {
                Some((Some(game), next)) => {
                    return writer.background_until(deadline, move |db| {
                        if replay {
                            game_pipeline::archive_staged_record(
                                db,
                                &game,
                                crate::games::ImportSource::Pgn,
                                id,
                                next,
                            )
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
                None => upload_file = Some(upload),
            }
        }
        ("archive", "scan") => {
            let cursor = ArchiveCheckpoint::decode(db.cursor(id)?.as_deref())?.into_ordinal(db)?;
            let saved = serde_json::to_string(&cursor)?;
            return writer.background_until(deadline, move |db| {
                game_pipeline::start_scan(db, id, &saved)
            });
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
    let release = upload_file
        .as_deref()
        .map(|file| staging.reserve_release(file))
        .transpose()?;
    writer.background_until(deadline, move |db| {
        let _release = &release;
        job_store::complete(db, id, &provider, &username, None)
    })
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

    fn next(&self, db: &JobReads) -> Result<ArchiveStep> {
        let limit = if self.legacy_after_id.is_some() {
            ARCHIVE_RESUME_PAGE
        } else {
            1
        };
        let page = db.archive_page(self.after_ordinal, self.through, limit)?;
        let last = page.last().map(|game| game.ordinal);
        Ok(
            match page.into_iter().find(|game| self.includes_id(&game.id)) {
                Some(game) => ArchiveStep::Game(game),
                None => last.map_or(ArchiveStep::Complete, ArchiveStep::SkipTo),
            },
        )
    }
}

#[derive(Serialize, Deserialize)]
struct ProviderCursor {
    from: i64,
    through: i64,
    next: usize,
    windows: Option<Vec<String>>,
    recounted_rejected: Option<usize>,
}

impl ProviderCursor {
    fn freeze(&mut self, provider: Provider, windows: Vec<String>) {
        // Schema 3 recorded an ordinal against a mutable Chess.com month list.
        // Reconcile every current month because inserting one before that ordinal can skip a month.
        if matches!(provider, Provider::ChessCom) && self.next != 0 {
            self.next = 0;
            self.recounted_rejected = Some(0);
        }
        self.windows = Some(windows);
    }

    fn advance(&mut self, rejected: usize) -> usize {
        self.next += 1;
        if let Some(total) = self.recounted_rejected.as_mut() {
            *total += rejected;
            0
        } else {
            rejected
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
    let upload = db.upload(id)?;
    if let Some(file) = &upload {
        let input = staging.open(file, deadline)?;
        match providers::upload_record(input, job.window_offset, &job.username)? {
            Some((Some(game), offset)) => {
                let source = match provider {
                    Provider::ChessCom => crate::games::ImportSource::ChessCom,
                    Provider::Lichess => crate::games::ImportSource::Lichess,
                };
                writer.background_until(deadline, move |db| {
                    game_pipeline::archive_staged_record(db, &game, source, id, offset)
                })?;
                return Ok(());
            }
            Some((None, offset)) => {
                writer.background_until(deadline, move |db| {
                    job_store::reject_staged_record(db, id, offset)
                })?;
                return Ok(());
            }
            None => {}
        }
    }
    let release = upload
        .as_deref()
        .map(|file| staging.reserve_release(file))
        .transpose()?;
    let mut cursor = match db.cursor(id)?.as_deref() {
        Some(json) => serde_json::from_str::<ProviderCursor>(json)?,
        None => {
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
    if cursor.windows.is_none() {
        let windows = provider.windows(feed, &user, cursor.from, cursor.through, deadline)?;
        cursor.freeze(provider, windows);
        let saved = serde_json::to_string(&cursor)?;
        writer.background_until(deadline, move |db| {
            let _release = &release;
            job_store::checkpoint_provider_window(db, id, &saved, None, 0)
        })?;
        return Ok(());
    }
    let windows = cursor
        .windows
        .as_ref()
        .context("provider inventory is missing")?;
    ensure!(
        cursor.next <= windows.len(),
        "saved provider checkpoint exceeds the window inventory"
    );
    let Some(window) = windows.get(cursor.next) else {
        let provider = job.provider.clone();
        let checkpoint = (
            cursor.through,
            cursor.recounted_rejected.unwrap_or_default(),
        );
        return writer.background_until(deadline, move |db| {
            let _release = &release;
            job_store::complete(db, id, &provider, &user, Some(checkpoint))
        });
    };
    if upload.is_none() {
        let pgn = feed.download(window, deadline)?;
        if !pgn.trim().is_empty() {
            ensure!(Instant::now() < deadline, "Provider turn timed out.");
            let staged = staging.worker(pgn.as_bytes())?;
            let saved = serde_json::to_string(&cursor)?;
            writer.background_until(deadline, move |db| {
                job_store::checkpoint_provider_window(db, id, &saved, Some(staged.id()), 0)?;
                Ok(())
            })?;
            return Ok(());
        }
    }
    let rejected = cursor.advance(job.window_rejected);
    let saved = serde_json::to_string(&cursor)?;
    writer.background_until(deadline, move |db| {
        let _release = &release;
        job_store::checkpoint_provider_window(db, id, &saved, None, rejected)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sealed_maintenance_batch(db: &mut Connection) -> Result<game_pipeline::DetectorBatch> {
        use crate::{chess, games};

        let pgn = "[White \"Learner\"]\n[Black \"Other\"]\n\
                   [FEN \"4k3/8/3K4/2Q5/8/8/8/8 w - - 0 1\"]\n\n1. Kc6 1/2-1/2";
        let game = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(db, &game)?;
        let game_id = &game.game.id;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status)
             VALUES ('archive','','mate_audit','running')",
            [],
        )?;
        let job = db.last_insert_rowid();
        let bytes = game_pipeline::prepare_mates(db, game_id, Instant::now() + GAME_TURN)?;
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
        game_pipeline::seal_detector(db, job, game_id, "mates")?;
        Ok(batch)
    }

    #[test]
    fn mate_maintenance_leaves_a_ready_window_at_saturated_tactic_allowance() -> Result<()> {
        use crate::{
            chess, daily_store,
            db::Database,
            queue_store, review,
            study::{AnswerAction, AnswerIntentV1, Next},
        };
        use rusqlite::{
            hooks::{AuthAction, AuthContext, Authorization},
            params,
        };

        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("db"))?;
        let study_time = Utc::now().timestamp();
        let day = daily_store::day_at(study_time)?;
        let fen = chess::fen(&chess::position("")?);
        db.execute(
            "UPDATE new_opening_settings SET opening_limit=0,tactic_limit=1",
            [],
        )?;
        for index in 0..=10 {
            let id = format!("fixture-{index:02}");
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES (?1,'tactic',?1,'white',?2,?1,'[\"e2e4\"]')",
                (&id, &fen),
            )?;
            if index != 0 {
                db.execute(
                    "INSERT INTO learning VALUES(?1,1,1,?2,?2)",
                    (&id, study_time - 60),
                )?;
            }
        }
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, study_time)?;
        let dataset = crate::db::dataset(&db)?;
        let next_study = |db: &mut Connection, after| {
            review::next_at(
                db,
                Next {
                    after,
                    dataset: Some(dataset.clone()),
                },
                study_time,
            )
        };
        let answer = |db: &mut Connection, attempt| {
            review::answer(
                db,
                AnswerIntentV1 {
                    attempt,
                    dataset: dataset.clone(),
                    action: AnswerAction::Play("e2e4".into()),
                },
            )
        };
        let charged = |db: &Connection| {
            db.query_row(
                "SELECT tactic_charged FROM daily_day WHERE day=?1",
                [&day],
                |row| row.get::<_, usize>(0),
            )
        };
        let mut after = None;
        while charged(&db)? == 0 {
            daily_store::order::prepare_test(&mut db, study_time)?;
            let issued = next_study(&mut db, after)?.context("Missing tactic before saturation")?;
            answer(&mut db, issued.attempt)?;
            after = Some(issued.attempt);
        }
        assert_eq!(charged(&db)?, 1);
        let counts = |db: &Connection| daily_store::counts(db, study_time).map(Option::unwrap);
        assert_eq!(counts(&db)?["new"], 0);
        assert!(counts(&db)?["reviews"].as_u64().unwrap() > 0);

        let batch = sealed_maintenance_batch(&mut db)?;
        let job = batch.job;
        let claim = |db: &mut Connection| {
            assert_eq!(job_store::next(db, None, true)?.unwrap().id, job);
            Ok::<_, anyhow::Error>(())
        };
        let checkpoint = |db: &Connection| {
            Ok::<_, anyhow::Error>(db.query_row(
                "SELECT detector_game,upload_file,window_offset,cursor FROM jobs WHERE id=?1",
                [job],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, u64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )?)
        };
        let initial_checkpoint = checkpoint(&db)?;
        let published = |db: &Connection| {
            Ok::<_, anyhow::Error>(db.query_row(
                "SELECT count(*) FROM game_mate_cards",
                [],
                |row| row.get::<_, usize>(0),
            )?)
        };
        let start = Instant::now();
        daily_store::prepare_test_day(&mut db, study_time)?;
        claim(&mut db)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "study" | "attempts" | "opening_runs",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let ready = db.unchecked_transaction()?;
        assert!(matches!(
            queue_store::maintenance_order(&ready, study_time)?,
            MaintenanceOrder::Offer(_)
        ));
        ready.commit()?;
        // Publishing a card also generates SQLite foreign-key bytecode for
        // incoming references. The deny-read witness above is for the owner
        // query, independent of preparing those constraint checks.
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let pacing = apply_mate_maintenance(
            &mut db,
            &batch,
            MateMaintenance::default(),
            start,
            study_time,
        )?;
        assert_eq!(
            counts(&db)?["preparing"],
            false,
            "maintenance invalidated the ready offer"
        );
        assert_eq!(checkpoint(&db)?, initial_checkpoint);
        assert_eq!(published(&db)?, 0);
        assert_eq!(pacing.wait(start), Some(STUDY_OFFER));

        db.execute(
            "INSERT INTO jobs(provider,username,operation,status)
             VALUES ('archive','','capture_new','queued')",
            [],
        )?;
        let unrelated = db.last_insert_rowid();
        assert_eq!(
            job_store::next(&mut db, None, false)?.unwrap().id,
            unrelated
        );
        job_store::complete(&mut db, unrelated, "archive", "", None)?;
        let offered =
            next_study(&mut db, after)?.context("No required offer during maintenance pacing")?;
        let card = crate::study_store::test_attempt_card(&db, offered.attempt)?;
        assert!(card.starts_with("fixture-") && card != "fixture-00");
        answer(&mut db, offered.attempt)?;

        // A published generation change during the offer restarts the quiet
        // interval. Use the real producer and keep the original sealed batch.
        let invalidate = |db: &Connection, id: &str| {
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES (?1,'tactic',?1,'white',?2,?1,'[\"e2e4\"]')",
                params![id, fen],
            )
        };
        invalidate(&db, "later")?;
        daily_store::prepare_test_day(&mut db, study_time)?;
        let elapsed = start + STUDY_OFFER;
        claim(&mut db)?;
        let pacing = apply_mate_maintenance(&mut db, &batch, pacing, elapsed, study_time)?;
        assert_eq!(checkpoint(&db)?, initial_checkpoint);
        assert_eq!(pacing.wait(elapsed), Some(STUDY_OFFER));
        invalidate(&db, "stale")?;
        let expired = elapsed + STUDY_OFFER;
        claim(&mut db)?;
        let pacing = apply_mate_maintenance(&mut db, &batch, pacing, expired, study_time)?;
        assert_eq!(checkpoint(&db)?, initial_checkpoint);
        assert_eq!(pacing.wait(expired), Some(MAINTENANCE_PROBE));
        assert_eq!(counts(&db)?["preparing"], true);

        daily_store::prepare_test_day(&mut db, study_time)?;
        let recovered = expired + MAINTENANCE_PROBE;
        claim(&mut db)?;
        let pacing = apply_mate_maintenance(&mut db, &batch, pacing, recovered, study_time)?;
        assert_eq!(checkpoint(&db)?, initial_checkpoint);
        assert_eq!(pacing.wait(recovered), Some(STUDY_OFFER));
        claim(&mut db)?;
        let pacing =
            apply_mate_maintenance(&mut db, &batch, pacing, recovered + STUDY_OFFER, study_time)?;
        assert_eq!(published(&db)?, 1);
        assert!(checkpoint(&db)?.1.is_none());
        assert_eq!(counts(&db)?["preparing"], true);
        assert!(pacing.wait(recovered + STUDY_OFFER).is_none());

        daily_store::prepare_test_day(&mut db, study_time)?;
        assert_eq!(charged(&db)?, 1);
        assert_eq!(counts(&db)?["new"], 0);
        assert_eq!(counts(&db)?["preparing"], false);
        assert!(next_study(&mut db, Some(offered.attempt))?.is_some());
        Ok(())
    }

    #[test]
    fn mate_maintenance_can_advance_while_opening_projection_stays_unavailable() -> Result<()> {
        use crate::{catalog, chess, daily_store, db::Database, review, study::Next};
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        for (deny_before_lane, has_tactics) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("db"))?;
            let study_time = Utc::now().timestamp();
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: "Opening projection denied".into(),
                    color: "white".into(),
                    route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
                    start_at: 0,
                },
                None,
            )?;
            if has_tactics {
                for id in ["first", "second"] {
                    db.execute(
                        "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                         VALUES (?1,'tactic',?1,'white',?2,?1,json_array('e2e4'))",
                        (id, chess::fen(&chess::position("")?)),
                    )?;
                    db.execute(
                        "INSERT INTO learning VALUES(?1,1,1,?2,?2)",
                        (id, study_time - 60),
                    )?;
                }
            }
            while !queue_store::seed_batch(&mut db)? {}
            if !deny_before_lane {
                daily_store::prepare_test_day(&mut db, study_time)?;
            }
            let batch = sealed_maintenance_batch(&mut db)?;

            db.flush_prepared_statement_cache();
            db.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "openings",
                    column_name: "canonical_route",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            if deny_before_lane {
                let error = daily_store::prepare_test_day(&mut db, study_time).unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("openings.canonical_route is prohibited"),
                    "{error:#}"
                );
            } else {
                db.execute("UPDATE study_order_state SET basis=NULL", [])?;
            }
            daily_store::order::prepare_test(&mut db, study_time)?;
            let (lane_published, fallback): (bool, bool) = db.query_row(
                "SELECT d.openings_version IS NOT NULL,o.opening_unavailable
                 FROM daily_day d JOIN study_order_state o ON o.day=d.day",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(lane_published, !deny_before_lane);
            assert_eq!(fallback, !deny_before_lane);
            assert_eq!(
                daily_store::counts(&db, study_time)?.unwrap()["preparing"],
                true
            );
            assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, batch.job);
            let start = Instant::now();
            let pacing = apply_mate_maintenance(
                &mut db,
                &batch,
                MateMaintenance::default(),
                start,
                study_time,
            )?;
            if has_tactics {
                assert_eq!(
                    pacing.wait(start),
                    Some(STUDY_OFFER),
                    "tactic offer despite opening outage"
                );
                let offered = review::next_at(
                    &mut db,
                    Next {
                        after: None,
                        dataset: None,
                    },
                    study_time,
                )?
                .context("Missing tactic from the available lane")?;
                assert_eq!(offered.kind, "tactic");
                assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, batch.job);
                apply_mate_maintenance(&mut db, &batch, pacing, start + STUDY_OFFER, study_time)?;
            } else {
                assert!(
                    pacing.wait(start).is_none(),
                    "fresh empty fallback should advance without a wait"
                );
            }
            let checkpoint: (Option<String>, i64) = db.query_row(
                "SELECT upload_file,added FROM jobs WHERE id=?1",
                [batch.job],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(
                checkpoint,
                (None, 1),
                "sealed progress while opening stays unavailable"
            );
            assert_eq!(
                daily_store::counts(&db, study_time)?.unwrap()["preparing"],
                true
            );
        }
        Ok(())
    }

    #[test]
    fn predecessor_chesscom_cursor_reconciles_changed_window_inventory() -> Result<()> {
        let mut saved: ProviderCursor =
            serde_json::from_str(r#"{"from":0,"through":100,"next":1}"#)?;
        saved.freeze(
            Provider::ChessCom,
            vec!["inserted".into(), "original".into(), "last".into()],
        );
        assert_eq!(saved.next, 0);
        assert_eq!(saved.advance(2), 0);
        let mut restarted: ProviderCursor = serde_json::from_str(&serde_json::to_string(&saved)?)?;
        assert_eq!(
            restarted.windows.as_ref().unwrap()[restarted.next],
            "original"
        );
        assert_eq!(restarted.advance(3), 0);
        assert_eq!(restarted.recounted_rejected, Some(5));
        let mut lichess: ProviderCursor =
            serde_json::from_str(r#"{"from":0,"through":100,"next":1}"#)?;
        lichess.freeze(Provider::Lichess, vec!["original".into(), "last".into()]);
        assert_eq!(lichess.next, 1);
        assert_eq!(lichess.advance(2), 2);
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
}
