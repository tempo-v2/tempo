use crate::{
    game_payload_store::{self, CHUNK, FILES, Kind, OutputProposal, Reclaim},
    job_store,
    writer::Writer,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, Transaction};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

pub(crate) use crate::game_payload_store::Unavailable;

const MANUAL_RETRY_MILLIS: i64 = 30_000;

#[cfg(test)]
pub(crate) fn reclaim_payload(db: &mut Connection, live: &[String], now: i64) -> Result<bool> {
    let tx = db.transaction()?;
    let progressed = reclaim_payload_in(&tx, live, now)?;
    tx.commit()?;
    Ok(progressed)
}

fn reclaim_payload_in(tx: &Transaction<'_>, live: &[String], now: i64) -> Result<bool> {
    let Reclaim::Progress { removed_output } = game_payload_store::reclaim(tx, live, now)? else {
        return Ok(false);
    };
    if let Some(job) = removed_output {
        job_store::finish_reclaimed_output(tx, job)?;
    }
    Ok(true)
}

#[derive(Clone)]
pub(crate) struct ManualStaging {
    staging: Staging,
    writer: Writer,
}

impl ManualStaging {
    pub(crate) fn execute(
        &self,
        id: String,
        pgn: &str,
        deadline: Instant,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Staged> {
        job_store::validate_manual_pgn(pgn, &*stopped)?;
        #[cfg(test)]
        if let Some(barrier) = &self.staging.before_manual_write {
            barrier();
        }
        self.staging.stage(
            &self.writer,
            Kind::Pgn,
            id,
            pgn.as_bytes(),
            deadline,
            stopped,
        )
    }
}

/// Keep this provisional payload live through the command that attaches it.
pub struct Staged {
    id: String,
    _lease: Arc<()>,
}

impl Staged {
    pub fn id(&self) -> &str {
        &self.id
    }
}

struct WorkerOutput {
    job: i64,
    id: String,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
enum OutputWriter<'a> {
    Ordinary(&'a Writer),
    Paced(&'a Writer),
}

impl<'a> OutputWriter<'a> {
    fn writer(self) -> &'a Writer {
        match self {
            Self::Ordinary(writer) | Self::Paced(writer) => writer,
        }
    }

    fn write<T: Send + 'static>(
        self,
        deadline: Instant,
        apply: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        match self {
            Self::Ordinary(writer) => writer.background_until(deadline, move |db| apply(db)),
            Self::Paced(writer) => writer.archive_write(deadline, move |tx| apply(tx)),
        }
    }

    fn append(self, id: String, offset: usize, bytes: Vec<u8>, deadline: Instant) -> Result<()> {
        match self {
            Self::Ordinary(writer) => writer.background_until(deadline, move |db| {
                game_payload_store::append(db, &id, offset, &bytes)
            }),
            Self::Paced(writer) => writer.archive_write(deadline, move |tx| {
                game_payload_store::append_in(tx, &id, offset, &bytes)
            }),
        }
    }
}

#[derive(Default)]
struct WorkerOutputs {
    provider: Mutex<Option<WorkerOutput>>,
    detector: Mutex<Option<WorkerOutput>>,
    comparison: Mutex<Option<WorkerOutput>>,
}

#[derive(Default)]
struct ReclaimSignals {
    pending: tokio::sync::Notify,
    progress: tokio::sync::Notify,
}

impl WorkerOutputs {
    fn slot(&self, kind: Kind) -> Result<&Mutex<Option<WorkerOutput>>> {
        match kind {
            Kind::Provider => Ok(&self.provider),
            Kind::Detector => Ok(&self.detector),
            Kind::Comparison => Ok(&self.comparison),
            Kind::Pgn => anyhow::bail!("manual uploads have a separate staging operation"),
        }
    }
}

#[derive(Clone, Default)]
pub struct Staging {
    worker_outputs: Arc<WorkerOutputs>,
    active: Arc<Mutex<HashMap<String, Weak<()>>>>,
    reclaim: Arc<ReclaimSignals>,
    #[cfg(test)]
    before_manual_write: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Staging {
    #[cfg(test)]
    pub fn start(_database: &Path) -> Result<Self> {
        Ok(Self::default())
    }

    #[cfg(test)]
    pub async fn wait_until_ready_for_test(&self) -> Result<()> {
        Ok(())
    }

    pub fn start_joinable(
        _database: &Path,
        writer: Writer,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(Self, std::thread::JoinHandle<Result<()>>)> {
        let staging = Self::default();
        let leases = staging.active.clone();
        let signals = staging.reclaim.clone();
        let runtime = tokio::runtime::Handle::current();
        let thread = std::thread::Builder::new()
            .name("tempo-games-payload-reclaim".into())
            .spawn(move || {
                let _runtime = runtime.enter();
                while !*shutdown.borrow() {
                    let active = leases.clone();
                    let started = Instant::now();
                    let result = writer.archive_write(
                        started + Duration::from_millis(250),
                        move |tx| {
                            let live: Vec<_> = active
                                .try_lock()
                                .map_err(|_| Unavailable)?
                                .iter()
                                .filter(|(_, lease)| lease.strong_count() > 0)
                                .map(|(id, _)| id.clone())
                                .collect();
                            reclaim_payload_in(
                                tx,
                                &live,
                                chrono::Utc::now().timestamp_millis(),
                            )
                        },
                    );
                    if !matches!(result, Ok(false)) {
                        use tempo_activity_wire::{timing, Operation, Outcome};
                        timing(Operation::PayloadReclaim, if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
                    }
                    let (wait, idle) = match result {
                        Ok(true) => {
                            signals.progress.notify_one();
                            (Duration::from_millis(20), false)
                        }
                        Ok(false) => (Duration::from_millis(250), true),
                        Err(error) => {
                            if !*shutdown.borrow()
                                && !error.is::<crate::writer::Unavailable>()
                                && !error.is::<Unavailable>()
                            {
                                eprintln!("Games payload reclamation will retry: {error:#}");
                            }
                            (Duration::from_millis(250), false)
                        }
                    };
                    let mut stop = shutdown.clone();
                    runtime.block_on(async {
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {}
                            _ = stop.wait_for(|stopping| *stopping) => {}
                            _ = signals.pending.notified(), if idle => {}
                        }
                    });
                }
                Ok(())
            })?;
        Ok((staging, thread))
    }

    pub(crate) fn request_reclaim(&self) {
        self.reclaim.pending.notify_one();
    }

    pub(crate) async fn reclaim_progress(&self) {
        self.reclaim.progress.notified().await;
    }

    #[cfg(test)]
    pub(crate) fn with_manual_barrier(
        mut self,
        barrier: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.before_manual_write = Some(Arc::new(barrier));
        self
    }

    pub(crate) fn manual_capability(&self, writer: Writer) -> ManualStaging {
        ManualStaging {
            staging: self.clone(),
            writer,
        }
    }

    /// Freeze a job-addressed proposal before computing or fetching bytes.
    /// Keep one complete source buffer per output role across turns. On
    /// restart, seal complete proposals without contacting the source and
    /// retire incomplete proposals.
    pub(crate) fn output_until(
        &self,
        writer: &Writer,
        job: i64,
        kind: Kind,
        basis: &str,
        deadline: Instant,
        produce: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Option<String>> {
        self.output_with(OutputWriter::Ordinary(writer), job, kind, basis, deadline, produce)
    }

    pub(crate) fn paced_output_until(
        &self,
        writer: &Writer,
        job: i64,
        kind: Kind,
        basis: &str,
        deadline: Instant,
        produce: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Option<String>> {
        self.output_with(OutputWriter::Paced(writer), job, kind, basis, deadline, produce)
    }

    fn output_with(
        &self,
        writer: OutputWriter<'_>,
        job: i64,
        kind: Kind,
        basis: &str,
        deadline: Instant,
        produce: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Option<String>> {
        let mut pending = self.worker_outputs.slot(kind)?.try_lock().map_err(|_| Unavailable)?;
        let proposal = writer.write(deadline, move |db| {
            game_payload_store::recover_output(db, job, kind)
        })?;
        let id = match proposal {
            Some(OutputProposal::Reclaiming) => return Err(Unavailable.into()),
            Some(OutputProposal::Complete { id, basis: saved_basis }) if saved_basis == basis => {
                if pending.as_ref().is_some_and(|buffer| buffer.job == job) {
                    *pending = None;
                }
                return Ok(Some(id));
            }
            Some(OutputProposal::Partial { id, basis: saved_basis, size, written })
                if saved_basis == basis && pending
                    .as_ref().is_some_and(|buffer| buffer.job == job && buffer.id == id) =>
            {
                let buffer = pending.as_ref().unwrap();
                if written == 0 && buffer.bytes.len() != size {
                    let id = id.clone();
                    let size = buffer.bytes.len();
                    writer.write(deadline, move |db| {
                        game_payload_store::size_output_reservation(db, &id, size)
                    })?;
                }
                Self::append_output(writer, &id, &buffer.bytes, written, deadline)?;
                *pending = None;
                return Ok(Some(id));
            }
            Some(OutputProposal::Partial { id, .. } | OutputProposal::Complete { id, .. }) => {
                if pending.as_ref().is_some_and(|buffer| buffer.job == job) {
                    *pending = None;
                }
                writer.write(deadline, move |db| {
                    game_payload_store::retire_output(db, job, &id)
                })?;
                return Err(Unavailable.into());
            }
            None => {
                ensure!(pending.is_none(), Unavailable);
                let id = format!("{:032x}", rand::random::<u128>());
                writer.write(deadline, {
                    let id = id.clone();
                    let basis = basis.to_owned();
                    move |db| game_payload_store::reserve_output(db, job, &id, &basis, kind, kind.limit())
                })?;
                id
            }
        };
        let bytes = produce()?;
        ensure!(bytes.len() <= kind.limit(), "Games output exceeds its byte limit");
        if bytes.is_empty() {
            writer.write(deadline, move |db| {
                game_payload_store::retire_output(db, job, &id)
            })?;
            return Ok(None);
        }
        *pending = Some(WorkerOutput { job, id: id.clone(), bytes });
        let buffer = pending.as_ref().unwrap();
        writer.write(deadline, {
            let id = id.clone();
            let size = buffer.bytes.len();
            move |db| game_payload_store::size_output_reservation(db, &id, size)
        })?;
        Self::append_output(writer, &id, &buffer.bytes, 0, deadline)?;
        *pending = None;
        Ok(Some(id))
    }

    pub(crate) fn forget_worker_output(&self, job: i64) {
        for kind in [Kind::Provider, Kind::Detector, Kind::Comparison] {
            if let Ok(mut pending) = self.worker_outputs.slot(kind).and_then(|slot| {
                slot.try_lock().map_err(|_| Unavailable.into())
            }) && pending.as_ref().is_some_and(|output| output.job == job)
            {
                *pending = None;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn hold_worker_output_for_test(
        &self,
        kind: Kind,
        job: i64,
        id: String,
        bytes: Vec<u8>,
    ) -> Result<()> {
        *self.worker_outputs.slot(kind)?.lock().unwrap() = Some(WorkerOutput { job, id, bytes });
        Ok(())
    }

    fn append_output(
        writer: OutputWriter<'_>,
        id: &str,
        bytes: &[u8],
        written: usize,
        deadline: Instant,
    ) -> Result<()> {
        let shutdown = writer.writer().stopping();
        for (ordinal, chunk) in bytes.chunks(CHUNK).enumerate().skip(written.div_ceil(CHUNK)) {
            ensure!(Instant::now() < deadline && !*shutdown.borrow(), Unavailable);
            writer.append(id.to_owned(), ordinal * CHUNK, chunk.to_vec(), deadline)?;
        }
        Ok(())
    }

    fn stage(
        &self,
        writer: &Writer,
        kind: Kind,
        id: String,
        bytes: &[u8],
        deadline: Instant,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Staged> {
        let (staged, written) =
            self.reserve(writer, kind, id, bytes.len(), deadline, stopped.clone())?;
        Self::append_all(writer, &staged, bytes, written, deadline, stopped)?;
        Ok(staged)
    }

    fn reserve(
        &self,
        writer: &Writer,
        kind: Kind,
        id: String,
        size: usize,
        deadline: Instant,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(Staged, usize)> {
        ensure!(size <= kind.limit(), "Games payload exceeds its byte limit");
        ensure!(!stopped(), Unavailable);
        let lease = Arc::new(());
        {
            let mut active = self.active.try_lock().map_err(|_| Unavailable)?;
            active.retain(|_, lease| lease.strong_count() > 0);
            ensure!(
                active.len() < FILES && !active.contains_key(&id),
                Unavailable
            );
            active.insert(id.clone(), Arc::downgrade(&lease));
        }
        let written = writer.background_until(deadline, {
            let id = id.clone();
            let stopped = stopped.clone();
            move |db| {
                ensure!(!stopped(), Unavailable);
                let reap_after = match kind {
                    Kind::Pgn => chrono::Utc::now().timestamp_millis() + MANUAL_RETRY_MILLIS,
                    _ => 0,
                };
                game_payload_store::reserve(db, &id, kind, size, reap_after)
            }
        })?;
        Ok((Staged { id, _lease: lease }, written))
    }

    fn append_all(
        writer: &Writer,
        staged: &Staged,
        bytes: &[u8],
        written: usize,
        deadline: Instant,
        stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<()> {
        for (ordinal, chunk) in bytes
            .chunks(CHUNK)
            .enumerate()
            .skip(written.div_ceil(CHUNK))
        {
            ensure!(!stopped(), Unavailable);
            let id = staged.id.clone();
            let stopped = stopped.clone();
            let chunk = chunk.to_vec();
            writer.background_until(deadline, move |db| {
                ensure!(!stopped(), Unavailable);
                game_payload_store::append(db, &id, ordinal * CHUNK, &chunk)
            })?;
        }
        ensure!(!stopped(), Unavailable);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Database, job_store::UploadIdentity};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[tokio::test]
    async fn payload_reclaimer_yields_ordinary_writer_admission() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db_path = directory.path().join("reclaim-lane.sqlite3");
        let mut db = Database::init(&db_path)?;
        game_payload_store::reserve(&db, "expired", Kind::Pgn, 1, 0)?;
        game_payload_store::append(&mut db, "expired", 0, b"a")?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let (writer, writer_thread) = Writer::start_joinable(db, None, shutdown.clone())?;
        let (started, entered) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let active = writer.submit(false, move |_| {
            let _ = started.send(());
            held.recv_timeout(Duration::from_secs(2))?;
            Ok(())
        })?;
        entered.await?;
        let (staging, reclaimer) = Staging::start_joinable(&db_path, writer.clone(), shutdown)?;
        let used_optional = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if writer.queued_background() != 0 {
                    break false;
                }
                if writer.queued_optional() {
                    break true;
                }
                tokio::task::yield_now().await;
            }
        }).await;
        release.send(())?;
        active.wait().await?;
        let reclaimed = tokio::time::timeout(Duration::from_secs(2), staging.reclaim_progress()).await;
        stop.send_replace(true);
        tokio::task::spawn_blocking(move || reclaimer.join().expect("reclaimer panicked")).await??;
        writer.close();
        tokio::task::spawn_blocking(move || writer_thread.join().expect("writer panicked")).await??;
        assert!(used_optional?, "Games cleanup took ordinary writer admission");
        reclaimed?;
        let db = Database::read(&db_path)?;
        let still_present = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM game_payload WHERE id='expired')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        assert!(!still_present);
        Ok(())
    }

    #[test]
    fn failed_unsealed_detector_releases_capacity_and_retries_through_admission() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("failed-detector.sqlite3");
        let mut db = Database::init(&database)?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','done')",
            [],
        )?;
        let parent = db.last_insert_rowid();
        let failed = job_store::stage(&db, parent, "capture_new")?;
        let sibling = job_store::stage(&db, parent, "fork_new")?;
        assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, failed);

        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        let _runtime = runtime.enter();
        let writer = Writer::start(db, None)?;
        let staging = Staging::start(&database)?;
        let deadline = || Instant::now() + Duration::from_secs(5);
        let error = staging
            .output_until(&writer, failed, Kind::Detector, "game", deadline(), || {
                anyhow::bail!("detector proof reached its deadline")
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "detector proof reached its deadline");

        writer.background_until(deadline(), move |db| {
            let failed_turn = job_store::FailedTurn {
                job_id: failed,
                message: error.to_string(),
            };
            assert!(job_store::next(db, Some(&failed_turn), true)?.is_none());
            assert!(reclaim_payload(db, &[], 0)?);
            assert!(!game_payload_store::output_held(db, failed)?);
            assert_eq!(job_store::next(db, None, true)?.unwrap().id, sibling);

            job_store::retry(db, failed)?;
            let views = job_store::views(db)?;
            assert_eq!(views.iter().find(|view| view.id == failed).unwrap().status, "queued");
            assert!(job_store::next(db, None, true)?.is_none());
            job_store::complete(db, sibling, "archive", "", None)?;
            assert_eq!(job_store::next(db, None, true)?.unwrap().id, failed);
            assert!(game_payload_store::output_held(db, failed)?);
            Ok(())
        })?;
        writer.close();
        Ok(())
    }

    #[test]
    fn reclaimed_output_checks_job_lifecycle_through_its_owner() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("reclaim-owner.sqlite3");
        let mut db = Database::init(&database)?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status) VALUES ('lichess','Learner','new','running')",
            [],
        )?;
        let job = db.last_insert_rowid();
        assert!(game_payload_store::admit_output(&db, job, "provider")?);
        game_payload_store::reserve_output(&db, job, "partial", "window", Kind::Provider, CHUNK + 1)?;
        game_payload_store::append(&mut db, "partial", 0, &vec![b'a'; CHUNK])?;
        assert!(job_store::next(&mut db, Some(&job_store::FailedTurn {
            job_id: job, message: "source failed".into(),
        }), true)?.is_none());

        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        let _runtime = runtime.enter();
        let writer = Writer::start(db, None)?;
        writer.background_until(Instant::now() + Duration::from_secs(5), move |db| {
            let denied = Arc::new(AtomicUsize::new(0));
            let observed = denied.clone();
            db.authorizer(Some(move |context: AuthContext<'_>| {
                if context.accessor.is_some() && matches!(
                    context.action,
                    AuthAction::Read { table_name: "jobs", column_name: "status" | "deferred_intake" }
                ) {
                    observed.fetch_add(1, Ordering::Relaxed);
                    Authorization::Deny
                } else {
                    Authorization::Allow
                }
            }));

            // A controlled reproduction of the removed Store-to-Job Store read.
            db.execute_batch(
                "CREATE TEMP TRIGGER reclaim_forbidden_job_read AFTER DELETE ON main.game_payload
                 WHEN OLD.output_job IS NOT NULL BEGIN
                     DELETE FROM game_output_lease WHERE job=OLD.output_job AND EXISTS(
                         SELECT 1 FROM jobs WHERE id=OLD.output_job
                           AND (status='failed' OR deferred_intake IS NOT NULL)
                     );
                 END;",
            )?;
            assert!(reclaim_payload(db, &[], 0).is_err());
            assert!(denied.load(Ordering::Relaxed) > 0);
            db.execute_batch("DROP TRIGGER reclaim_forbidden_job_read")?;

            // Even after the physical delete, a failed lifecycle settlement
            // rolls back chunk deletion, payload removal, and lease release.
            db.execute_batch(
                "CREATE TEMP TRIGGER reclaim_lease_abort BEFORE DELETE ON main.game_output_lease
                 BEGIN SELECT RAISE(ABORT, 'reclaim test failure'); END;",
            )?;
            assert!(reclaim_payload(db, &[], 0).is_err());
            assert_eq!(game_payload_store::read_chunk(db, "partial", 0)?.len(), CHUNK);
            assert!(game_payload_store::output_held(db, job)?);
            db.execute_batch("DROP TRIGGER reclaim_lease_abort")?;

            denied.store(0, Ordering::Relaxed);
            assert!(reclaim_payload(db, &[], 0)?);
            assert_eq!(denied.load(Ordering::Relaxed), 0);
            assert!(game_payload_store::read_chunk(db, "partial", 0).is_err());
            assert!(!game_payload_store::output_held(db, job)?);
            assert!(game_payload_store::output_available(db, "provider")?);
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            Ok(())
        })?;
        writer.close();
        Ok(())
    }

    #[test]
    fn output_resume_preserves_live_prefix_and_recovers_complete_without_source() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("output-resume.sqlite3");
        let mut db = Database::init(&database)?;
        db.execute(
            "INSERT INTO jobs(provider,username,operation,status) VALUES ('lichess','Learner','new','running')",
            [],
        )?;
        let job = db.last_insert_rowid();
        assert!(game_payload_store::admit_output(&db, job, "provider")?);
        let mut bytes = vec![b'a'; CHUNK];
        bytes.extend_from_slice(b"tail");
        game_payload_store::reserve_output(&db, job, "prefix", "window", Kind::Provider, bytes.len())?;
        game_payload_store::append(&mut db, "prefix", 0, &bytes[..CHUNK])?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        let _runtime = runtime.enter();
        let writer = Writer::start(db, None)?;
        let staging = Staging::start(&database)?;
        *staging.worker_outputs.slot(Kind::Provider)?.lock().unwrap() = Some(WorkerOutput {
            job, id: "prefix".into(), bytes,
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(staging.output_until(&writer, job, Kind::Provider, "window", deadline, || {
            panic!("source fetched twice after committed prefix")
        })?.as_deref(), Some("prefix"));
        let restarted = Staging::start(&database)?;
        assert_eq!(restarted.output_until(&writer, job, Kind::Provider, "window", deadline, || {
            panic!("complete proposal fetched its source after restart")
        })?.as_deref(), Some("prefix"));
        writer.background_until(deadline, move |db| {
            assert_eq!(game_payload_store::read_chunk(db, "prefix", 0)?, vec![b'a'; CHUNK]);
            assert_eq!(game_payload_store::read_chunk(db, "prefix", 1)?, b"tail");
            let expected = crate::job_store::provider_cursor(db, job)?;
            crate::job_store::checkpoint_provider_window(db, &expected, "cursor", Some("prefix"), 0)?;
            let job = crate::job_store::next(db, None, true)?.unwrap();
            assert_eq!(job.window_offset, 0);
            let expected = crate::job_store::provider_cursor(db, job.id)?;
            crate::job_store::checkpoint_provider_window(db, &expected, "next-cursor", None, 0)?;
            assert!(reclaim_payload(db, &[], 0)?);
            game_payload_store::reserve_output(db, job.id, "abandoned", "next-window", Kind::Provider, CHUNK + 1)?;
            game_payload_store::append(db, "abandoned", 0, &vec![b'b'; CHUNK])?;
            Ok(())
        })?;
        assert!(restarted.output_until(&writer, job, Kind::Provider, "next-window", deadline, || {
            panic!("replacement fetched before abandoned prefix retired")
        }).unwrap_err().is::<Unavailable>());
        writer.background_until(deadline, move |db| {
            assert!(reclaim_payload(db, &[], 0)?);
            assert!(game_payload_store::read_chunk(db, "abandoned", 0).is_err());
            Ok(())
        })?;
        let replacement = restarted.output_until(&writer, job, Kind::Provider, "next-window", deadline, || {
            Ok(b"fresh body".to_vec())
        })?.unwrap();
        writer.background_until(deadline, move |db| {
            assert_eq!(game_payload_store::read_chunk(db, &replacement, 0)?, b"fresh body");
            Ok(())
        })?;
        Ok(())
    }

    // The cancellation callback may be polled at several validation and staging
    // boundaries. The fixtures interrupt only after a real chunk transaction.
    fn mark_upload_chunk_write(db: &Connection) -> Arc<AtomicBool> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let chunk = Arc::new(AtomicBool::new(false));
        let write_marker = chunk.clone();
        db.authorizer(Some(move |context: AuthContext<'_>| {
            if matches!(
                context.action,
                AuthAction::Update { table_name: "game_payload", column_name: "written" }
            ) {
                write_marker.store(true, Ordering::Relaxed);
            }
            Authorization::Allow
        }));
        chunk
    }

    #[test]
    fn matching_upload_resumes_committed_prefix_after_interruption() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("resume.sqlite3");
        let db = Database::init(&database)?;
        let dataset = crate::db::dataset(&db)?;
        let chunk = mark_upload_chunk_write(&db);
        let interrupted = Arc::new(AtomicBool::new(false));
        let committed = interrupted.clone();
        db.commit_hook(Some(move || {
            if chunk.swap(false, Ordering::Relaxed) {
                committed.store(true, Ordering::Relaxed);
            }
            false
        }));
        let writer = Writer::start(db, None)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let _entered = runtime.enter();
        let pgn = "e".repeat(CHUNK * 2 + 3);
        let request = "aaaaaaaa-0000-4000-8000-000000000006".to_owned();
        let identity =
            UploadIdentity::new(dataset.clone(), request.clone(), "Learner", &pgn, &|| false)?;
        let key = identity.provisional_key();
        let staging = Staging::start(&database)?.manual_capability(writer.clone());
        let failure = staging.execute(
            key.clone(),
            &pgn,
            Instant::now() + Duration::from_secs(3),
            Arc::new(move || interrupted.load(Ordering::Relaxed)),
        );
        assert!(failure.err().is_some_and(|error| error.is::<Unavailable>()));
        let db = Database::read(&database)?;
        let written: usize = db.query_row(
            "SELECT written FROM game_payload WHERE id=?1",
            [&key],
            |row| row.get(0),
        )?;
        assert_eq!(written, CHUNK);
        assert_eq!(
            game_payload_store::read_chunk(&db, &key, 0)?,
            pgn.as_bytes()[..CHUNK]
        );
        assert!(identity.receipt(&db)?.is_none());
        let changed = UploadIdentity::new(dataset, request, "Learner", "changed", &|| false)?;
        assert_ne!(changed.provisional_key(), key);
        let staging = Staging::start(&database)?.manual_capability(writer.clone());
        let resumed = staging.execute(
            key.clone(),
            &pgn,
            Instant::now() + Duration::from_secs(3),
            Arc::new(|| false),
        )?;
        assert_eq!(resumed.id(), key);
        assert_eq!(game_payload_store::read_chunk(&db, &key, 2)?, b"eee");
        assert_eq!(
            db.query_row("SELECT count(*) FROM game_payload", [], |row| row
                .get::<_, u32>(0))?,
            1
        );
        Ok(())
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn maximum_upload_resumes_while_foreground_answer_commits() -> Result<()> {
        use crate::{
            catalog, chess, daily_store, queue_store, review,
            study::{AnswerAction, AnswerIntentV1, Next},
        };

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("maximum.sqlite3");
        let mut db = Database::init(&database)?;
        let dataset = crate::db::dataset(&db)?;
        let route = chess::Route {
            fen: chess::fen(&chess::position("")?),
            moves: vec!["e2e4".into()],
        };
        let tactic = catalog::prepare_tactic(catalog::TacticInput {
            name: "Fixture",
            route: &route,
            answers: &route.moves,
            source: None,
        })?;
        catalog::apply_tactic(&mut db, &tactic)?;
        queue_store::seed_batch(&mut db)?;
        daily_store::prepare_test_day(&mut db, chrono::Utc::now().timestamp())?;
        let attempt = review::next(
            &mut db,
            Next {
                after: None,
                dataset: None,
            },
        )?
        .unwrap()
        .attempt;

        let mut db_read = Database::read(&database)?;
        let pinned = db_read.transaction()?;
        pinned.query_row("SELECT count(*) FROM game_payload", [], |row| {
            row.get::<_, i64>(0)
        })?;

        let chunks_written = Arc::new(AtomicUsize::new(0));
        let committed_chunks = chunks_written.clone();
        const SAMPLE_BYTES:usize=64*1024*1024;
        let half_chunks = SAMPLE_BYTES / 2 / CHUNK;
        let measure_answer = Arc::new(AtomicBool::new(false));
        let answer_marker = measure_answer.clone();
        let chunk_marker = mark_upload_chunk_write(&db);
        let (in_commit, entered) = tokio::sync::oneshot::channel();
        let (continue_commit, continue_chunk) = std::sync::mpsc::channel();
        let (answer_commit, answer_in_commit) = tokio::sync::oneshot::channel();
        let (mut chunk_started, mut answer_started) = (Some(in_commit), Some(answer_commit));
        db.commit_hook(Some(move || {
            if answer_marker.swap(false, Ordering::Relaxed) {
                if let Some(entered) = answer_started.take() {
                    let _ = entered.send(Instant::now());
                }
            } else if chunk_marker.swap(false, Ordering::Relaxed) {
                let previous = committed_chunks.fetch_add(1, Ordering::Relaxed);
                if previous == half_chunks && let Some(entered) = chunk_started.take() {
                    let _ = entered.send(());
                    return continue_chunk.recv_timeout(Duration::from_secs(3)).is_err();
                }
            }
            false
        }));
        let writer = Writer::start(db, None)?;
        let pgn = Arc::new("e".repeat(SAMPLE_BYTES));
        let identity = UploadIdentity::new(
            dataset.clone(),
            "aaaaaaaa-0000-4000-8000-000000000005".into(),
            "Learner",
            &pgn,
            &|| false,
        )?;
        let key = identity.provisional_key();
        let start = Instant::now();
        let stopped = tokio::task::spawn_blocking({
            let staging = Staging::start(&database)?.manual_capability(writer.clone());
            let pgn = pgn.clone();
            let key = key.clone();
            move || {
                staging.execute(
                    key,
                    &pgn,
                    start + Duration::from_secs(10),
                    Arc::new(move || chunks_written.load(Ordering::Relaxed) >= half_chunks),
                )
            }
        })
        .await?;
        assert!(stopped.err().is_some_and(|error| error.is::<Unavailable>()));
        let reader = Database::read(&database)?;
        let progress: usize = reader.query_row(
            "SELECT written FROM game_payload WHERE id=?1",
            [&key],
            |row| row.get(0),
        )?;
        assert_eq!(progress, SAMPLE_BYTES / 2);
        assert!(identity.receipt(&reader)?.is_none());

        let started_stage = Instant::now();
        let resumed = tokio::task::spawn_blocking({
            let staging = Staging::start(&database)?.manual_capability(writer.clone());
            let key = key.clone();
            move || {
                staging.execute(
                    key,
                    &pgn,
                    started_stage + Duration::from_secs(10),
                    Arc::new(|| false),
                )
            }
        });
        tokio::time::timeout(Duration::from_secs(3), entered).await??;
        let queued = Instant::now();
        let (answer_entered, answer_in_sql) = tokio::sync::oneshot::channel();
        let foreground = writer.submit(false, move |db| {
            let _ = answer_entered.send(Instant::now());
            measure_answer.store(true, Ordering::Relaxed);
            review::answer(
                db,
                AnswerIntentV1 {
                    dataset,
                    attempt,
                    action: AnswerAction::Play("e2e4".into()),
                },
            )
        })?;
        continue_commit.send(())?;
        let result = foreground.wait().await?;
        let answered = Instant::now();
        let sql = tokio::time::timeout(Duration::from_secs(3), answer_in_sql).await??;
        let commit = tokio::time::timeout(Duration::from_secs(3), answer_in_commit).await??;
        assert_eq!(serde_json::to_value(result)?["rating"], "Good");
        assert!(
            !resumed.is_finished(),
            "foreground Answer waited for the full upload"
        );
        let staged = resumed.await??;
        let job = writer
            .foreground(move |db| {
                let result = crate::job_store::accept_upload(
                    db,
                    &identity,
                    staged.id(),
                    &crate::jobs::Admission::Enabled,
                )?;
                let first = result.id;
                assert_eq!(
                    crate::job_store::accept_upload(
                        db,
                        &identity,
                        staged.id(),
                        &crate::jobs::Admission::Unavailable
                    )?
                    .id,
                    first
                );
                Ok(first)
            })
            .await?;
        assert!(job > 0);
        assert_eq!(
            reader.query_row(
                "SELECT count(*) FROM game_payload_chunk WHERE payload=?1",
                [&key],
                |row| row.get::<_, usize>(0)
            )?,
            256
        );
        assert_eq!(
            reader.query_row("SELECT count(*) FROM game_upload_receipt", [], |row| row
                .get::<_, usize>(
                0
            ))?,
            1
        );
        eprintln!(
            "64 MiB resumed stage+receipt {:?}; foreground Answer queue wait {:?}, SQL {:?}, commit+delivery {:?}",
            started_stage.elapsed(),
            sql.duration_since(queued),
            commit.duration_since(sql),
            answered.duration_since(commit)
        );
        pinned.commit()?;
        Ok(())
    }
    #[test]
    fn failed_accepted_uploads_stay_charged_and_replay_when_manual_intake_is_full() -> Result<()> {
        use crate::{job_store, jobs::Admission};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("quota.sqlite3");
        let mut db = Database::init(&path)?;
        let dataset = crate::db::dataset(&db)?;
        let pgn = "1. e4 *";
        let mut jobs = Vec::new();
        for index in 1..=4 {
            let identity = UploadIdentity::new(
                dataset.clone(),
                format!("aaaaaaaa-0000-4000-8000-{index:012}"),
                "Learner",
                pgn,
                &|| false,
            )?;
            let key = identity.provisional_key();
            let reserved = game_payload_store::reserve(&db, &key, Kind::Pgn, pgn.len(), i64::MAX);
            if index == 4 {
                assert!(reserved.unwrap_err().is::<Unavailable>());
                assert!(identity.receipt(&db)?.is_none());
                break;
            }
            assert_eq!(reserved?, 0);
            game_payload_store::append(&mut db, &key, 0, pgn.as_bytes())?;
            let id = job_store::accept_upload(&mut db, &identity, &key, &Admission::Enabled)?.id;
            assert_eq!(job_store::next(&mut db, None, true)?.unwrap().id, id);
            assert!(
                job_store::next(
                    &mut db,
                    Some(&job_store::FailedTurn {
                        job_id: id,
                        message: "retained fixture failure".into(),
                    }),
                    true
                )?
                .is_none()
            );
            jobs.push((identity, key, id));
        }
        let count: (usize, usize) =
            db.query_row("SELECT files,bytes FROM game_payload_quota", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        assert_eq!(count, (3, 3 * pgn.len()));
        assert!(!reclaim_payload(&mut db, &[], i64::MAX)?);
        for (identity, key, id) in jobs {
            assert_eq!(
                job_store::accept_upload(&mut db, &identity, &key, &Admission::Unavailable)?.id,
                id
            );
        }
        Ok(())
    }
}
