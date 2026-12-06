use crate::db::Database;
use anyhow::{Result, ensure};
use rusqlite::{Connection, ErrorCode};
use serde::Serialize;
use std::{
    fs::File,
    io::{self, Write},
    os::fd::AsFd,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, SemaphorePermit};

pub(crate) const DEADLINE: Duration = Duration::from_millis(250);
const REQUIRED_DEADLINE: Duration = Duration::from_millis(750);
pub(crate) const VM_BUDGET: u32 = 2_000_000;
const CLOCK_CHECK_INTERVAL: u32 = 1_000;
const MAX_JSON: usize = 2 * 1024 * 1024;
#[derive(Debug, Clone, Copy)]
pub struct Unavailable;

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This view is temporarily unavailable.")
    }
}
impl std::error::Error for Unavailable {}

#[derive(Clone, Copy, Debug)]
pub enum Reader {
    Counts,
    GamesStatus,
    Repertoires,
    GamesArchive,
    GameReplay,
    Openings,
    OpeningForEdit,
    Tactics,
    LichessPacks,
    LichessMembers,
    LichessPlays,
    ProviderSettings,
    OpeningSettings,
    Coverage,
    CoverageGaps,
    CoverageStudied,
    VariantList,
    VariantReplacements,
    VariantPreview,
    VariantCompare,
    VariantSave,
    CurrentStudy,
    OpeningLabel,
    OpeningHandoff,
    RepertoireSimilarity,
    RepertoireChoice,
    FeedbackRepertoires,
    ApplicationContext,
    CaptureContext,
    GameFeedback,
    OpeningMissPreview,
    OpeningMissReceipt,
    OpeningPriorityStatus,
    StudyAddition,
    BookMissStatus,
    BookMissSettings,
    GameSyncSettings,
    CaptureReceipt,
    Drill,
    GameDeparture,
    OpeningPlaybackSettings,
    RepertoireReviewScan,
    RepertoireReviewRoutes,
    RepertoireReviewPair,
    RepertoireReviewPreview,
    RepertoireReviewSave,
    ForkReview,
    GameOpeningReview,
    OpeningBrowser,
    OpeningBrowserConflict,
    OpeningBrowserAnchor,
    OpeningBrowserSaveReceipt,
    OpeningEditStatus,
    BetterCaptures,
    PositionNotes,
    MarkedCards,
    MarkedCardDetail,
    StudyCardNotes,
    OpeningRemovalPreview,
    TacticFeedback,
    TacticForEdit,
    TacticTitle,
    OpeningPatterns,
}

impl Reader {
    fn is_required_study_read(self) -> bool {
        matches!(self, Self::CurrentStudy | Self::ApplicationContext)
    }

    fn deadline(self) -> Instant {
        Instant::now()
            + if self.is_required_study_read() {
                REQUIRED_DEADLINE
            } else {
                DEADLINE
            }
    }

    pub(super) fn slot(self) -> &'static Semaphore {
        const LANES: usize = Reader::OpeningPatterns as usize + 1;
        static SLOTS: [Semaphore; LANES] = [const { Semaphore::const_new(1) }; LANES];
        &SLOTS[self as usize]
    }

    fn hides_read_errors(self) -> bool {
        matches!(
            self,
            Self::Counts
                | Self::OpeningLabel
                | Self::OpeningPlaybackSettings
                | Self::GamesStatus
                | Self::Repertoires
        )
    }
}

pub async fn read<T: Serialize + 'static>(
    reader: Reader,
    database: PathBuf,
    work: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
) -> Result<Vec<u8>> {
    read_until(reader, database, |db, _| work(db)).await
}

pub async fn read_until<T: Serialize + 'static>(
    reader: Reader,
    database: PathBuf,
    work: impl FnOnce(&mut Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> Result<Vec<u8>> {
    project_before(reader, database, reader.deadline(), VM_BUDGET, work, encode).await
}

/// Serialize while the read's deadline and response size limit still apply.
pub(crate) fn encode<T: Serialize>(
    value: T,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
) -> Result<Vec<u8>> {
    let mut output = JsonBody {
        bytes: Vec::new(),
        deadline,
        cancelled,
    };
    serde_json::to_writer(&mut output, &value).map_err(|_| Unavailable)?;
    ensure!(Instant::now() < deadline, Unavailable);
    Ok(output.bytes)
}

/// Intermediates bounded by the addressed operation's own row and field limits.
pub async fn read_value<T: Send + 'static>(
    reader: Reader,
    database: PathBuf,
    work: impl FnOnce(&mut Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> Result<T> {
    project_before(
        reader,
        database,
        reader.deadline(),
        VM_BUDGET,
        work,
        |value, _, _| Ok(value),
    )
    .await
}

pub(crate) async fn project_before<T: 'static, U: Send + 'static>(
    reader: Reader,
    database: PathBuf,
    deadline: Instant,
    sql_steps: u32,
    work: impl FnOnce(&mut Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
    project: impl FnOnce(T, Instant, Arc<AtomicBool>) -> Result<U> + Send + 'static,
) -> Result<U> {
    let admission = Admission::new(reader, deadline)?;
    admission.project(database, sql_steps, work, project).await
}

// Diagnose required reads without exposing projection contents or logging each retry.
struct ReadTrace {
    reader: Reader,
    started: Instant,
    stage: AtomicU8,
    steps: AtomicU32,
    sqlite_code: AtomicI32,
}

impl ReadTrace {
    fn new(reader: Reader) -> Option<Arc<Self>> {
        reader.is_required_study_read().then(|| {
            Arc::new(Self {
                reader,
                started: Instant::now(),
                stage: AtomicU8::new(0),
                steps: AtomicU32::new(0),
                sqlite_code: AtomicI32::new(0),
            })
        })
    }

    fn stage(&self, stage: u8) {
        self.stage.store(stage, Ordering::Relaxed);
    }

    fn sqlite(&self, error: &anyhow::Error) {
        if let Some(code) = error.chain().find_map(|cause| {
            cause
                .downcast_ref::<rusqlite::Error>()?
                .sqlite_error()
                .map(|detail| detail.extended_code)
        }) {
            self.sqlite_code.store(code, Ordering::Relaxed);
        }
    }

    fn report(&self, reason: &'static str, lane_occupied: bool) {
        static LAST: [Mutex<Option<Instant>>; 2] = [const { Mutex::new(None) }; 2];
        static WRITER: Semaphore = Semaphore::const_new(1);
        let Ok(mut last) =
            LAST[usize::from(matches!(self.reader, Reader::CurrentStudy))].try_lock()
        else {
            return;
        };
        let now = Instant::now();
        if last.is_some_and(|seen| now.duration_since(seen) < Duration::from_secs(5)) {
            return;
        }
        let Ok(writer) = WRITER.try_acquire() else {
            return;
        };
        *last = Some(now);
        drop(last);

        let reader = self.reader;
        let stage =
            ["dispatch", "open", "query", "encode"][self.stage.load(Ordering::Relaxed) as usize];
        let elapsed_ms = now.duration_since(self.started).as_millis();
        let steps = self.steps.load(Ordering::Relaxed);
        let sqlite_code = self.sqlite_code.load(Ordering::Relaxed);

        // Isolate filesystem latency from HTTP responses and runtime shutdown.
        // Keep the only writer slot until the physical write returns.
        let _ = std::thread::Builder::new().spawn(move || {
            let _writer = writer;
            let Ok(fd) = io::stderr().as_fd().try_clone_to_owned() else {
                return;
            };
            let mut sink = File::from(fd);
            if !sink.metadata().is_ok_and(|metadata| metadata.is_file()) {
                return;
            }
            let line = format!(
                "Required read reader={reader:?} stage={stage} reason={reason} elapsed_ms={elapsed_ms} sql_steps_sample={steps} sqlite_code={sqlite_code} lane_occupied={lane_occupied}\n",
            );
            let _ = sink.write_all(line.as_bytes());
        });
    }
}

pub(crate) struct Admission {
    reader: Reader,
    permit: SemaphorePermit<'static>,
    deadline: Instant,
    trace: Option<Arc<ReadTrace>>,
}

impl Admission {
    pub fn new(reader: Reader, deadline: Instant) -> Result<Self> {
        let trace = ReadTrace::new(reader);
        let permit = reader.slot().try_acquire().map_err(|_| {
            if let Some(trace) = &trace {
                trace.report("admission_refused", true);
            }
            Unavailable
        })?;
        Ok(Self {
            reader,
            permit,
            deadline,
            trace,
        })
    }

    pub async fn project<T: 'static, U: Send + 'static>(
        self,
        database: PathBuf,
        sql_steps: u32,
        work: impl FnOnce(&mut Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
        project: impl FnOnce(T, Instant, Arc<AtomicBool>) -> Result<U> + Send + 'static,
    ) -> Result<U> {
        let reader = self.reader;
        let trace = self.trace.clone();
        let result = run_before(self.permit, self.deadline, move |deadline, cancelled| {
            if let Some(trace) = &trace {
                trace.stage(1);
            }
            let mut db =
                Database::read_with_busy_timeout(&database, Duration::ZERO).map_err(|error| {
                    if let Some(trace) = &trace {
                        trace.sqlite(&error);
                    }
                    Unavailable
                })?;
            if let Some(trace) = &trace {
                trace.stage(2);
            }
            limit_query_traced(&db, deadline, sql_steps, cancelled.clone(), trace.clone());
            let stopped = || Instant::now() >= deadline || cancelled.load(Ordering::Relaxed);
            let value = work(&mut db, &stopped).map_err(|error| {
                if let Some(trace) = &trace {
                    trace.sqlite(&error);
                }
                if reader.hides_read_errors()
                    || error.chain().any(|cause| {
                        matches!(cause.downcast_ref::<rusqlite::Error>(),
                    Some(rusqlite::Error::SqliteFailure(detail, _)) if matches!(
                        detail.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked |
                        ErrorCode::OperationInterrupted))
                    })
                {
                    Unavailable.into()
                } else {
                    error
                }
            })?;
            ensure!(!stopped(), Unavailable);
            if let Some(trace) = &trace {
                trace.stage(3);
            }
            project(value, deadline, cancelled)
        })
        .await;
        if let (Some(trace), Err(error)) = (&self.trace, &result) {
            let reason = if Instant::now() >= self.deadline {
                "deadline"
            } else if trace.steps.load(Ordering::Relaxed) >= sql_steps {
                "sql_budget"
            } else if error.is::<Unavailable>() {
                "unavailable"
            } else {
                "work_error"
            };
            trace.report(reason, reader.slot().available_permits() == 0);
        }
        result
    }
}

struct JsonBody {
    bytes: Vec<u8>,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

impl Write for JsonBody {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_JSON - self.bytes.len()
            || Instant::now() >= self.deadline
            || self.cancelled.load(Ordering::Relaxed)
        {
            return Err(io::Error::other(Unavailable));
        }
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CancelRead {
    cancelled: Arc<AtomicBool>,
    task: tokio::task::AbortHandle,
}

impl Drop for CancelRead {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.task.abort();
    }
}

#[cfg(test)]
async fn run<T: Send + 'static>(
    slot: &'static Semaphore,
    timeout: Duration,
    work: impl FnOnce(Instant, Arc<AtomicBool>) -> Result<T> + Send + 'static,
) -> Result<T> {
    run_before(
        slot.try_acquire().map_err(|_| Unavailable)?,
        Instant::now() + timeout,
        work,
    )
    .await
}

async fn run_before<T: Send + 'static>(
    permit: SemaphorePermit<'static>,
    deadline: Instant,
    work: impl FnOnce(Instant, Arc<AtomicBool>) -> Result<T> + Send + 'static,
) -> Result<T> {
    ensure!(Instant::now() < deadline, Unavailable);
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = cancelled.clone();
    let mut task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        ensure!(
            Instant::now() < deadline && !worker_cancelled.load(Ordering::Relaxed),
            Unavailable
        );
        work(deadline, worker_cancelled)
    });
    let _cancel = CancelRead {
        cancelled,
        task: task.abort_handle(),
    };
    tokio::time::timeout_at(deadline.into(), &mut task)
        .await
        .map_err(|_| Unavailable)?
        .map_err(|_| Unavailable)?
}

#[cfg(test)]
fn limit_query(db: &Connection, deadline: Instant, budget: u32, cancelled: Arc<AtomicBool>) {
    limit_query_traced(db, deadline, budget, cancelled, None)
}

fn limit_query_traced(
    db: &Connection,
    deadline: Instant,
    budget: u32,
    cancelled: Arc<AtomicBool>,
    trace: Option<Arc<ReadTrace>>,
) {
    let mut steps = 0_u32;
    db.progress_handler(
        1,
        Some(move || {
            steps += 1;
            let clock_check = steps.is_multiple_of(CLOCK_CHECK_INTERVAL);
            if (clock_check || steps >= budget)
                && let Some(trace) = &trace
            {
                trace.steps.store(steps, Ordering::Relaxed);
            }
            steps >= budget
                || (clock_check
                    && (Instant::now() >= deadline || cancelled.load(Ordering::Relaxed)))
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[test]
    fn statement_work_accumulates_across_queries() -> Result<()> {
        let db = Connection::open_in_memory()?;
        limit_query(
            &db,
            Instant::now() + Duration::from_secs(2),
            8_000,
            Arc::default(),
        );
        let select = "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<260)
                      SELECT sum(i) FROM n";
        assert_eq!(
            db.query_row(select, [], |row| row.get::<_, i64>(0))?,
            33_930
        );
        assert!(matches!(
            db.query_row(select, [], |row| row.get::<_, i64>(0)),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::OperationInterrupted
        ));
        // Even work below a coarse progress interval contributes to the shared budget.
        limit_query(
            &db,
            Instant::now() + Duration::from_secs(2),
            100,
            Arc::default(),
        );
        let completed = (0..100)
            .take_while(|_| db.execute_batch("SELECT 1").is_ok())
            .count();
        assert!(completed > 0 && completed < 100);
        Ok(())
    }

    #[tokio::test]
    async fn timed_out_work_keeps_slot_until_worker_exits() {
        static TEST_SLOT: Semaphore = Semaphore::const_new(1);
        let (started, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let task = tokio::spawn(run(&TEST_SLOT, DEADLINE, move |_, _| {
            started.send(()).unwrap();
            held.blocking_recv().unwrap();
            Ok(())
        }));
        running.await.unwrap();
        assert!(task.await.unwrap().unwrap_err().is::<Unavailable>());
        assert!(
            run(&TEST_SLOT, DEADLINE, |_, _| Ok(()))
                .await
                .unwrap_err()
                .is::<Unavailable>()
        );
        release.send(()).unwrap();
        let available = tokio::time::timeout(Duration::from_secs(1), TEST_SLOT.acquire())
            .await
            .unwrap()
            .unwrap();
        drop(available);
        run(&TEST_SLOT, DEADLINE, |_, _| Ok(())).await.unwrap();
    }

    #[test]
    fn response_budget_keeps_partial_json_private() -> Result<()> {
        let mut body = JsonBody {
            bytes: Vec::new(),
            deadline: Instant::now() + Duration::from_secs(2),
            cancelled: Arc::default(),
        };
        body.write_all(&vec![0; MAX_JSON])?;
        assert!(body.write_all(b"extra").is_err());
        assert_eq!(body.bytes.len(), MAX_JSON);
        Ok(())
    }

    #[tokio::test]
    async fn dropped_caller_does_not_release_a_running_read() {
        let slot = Reader::GamesArchive.slot();
        let (started, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let call = tokio::spawn(run(slot, DEADLINE, move |_, cancelled| {
            started.send(()).unwrap();
            held.blocking_recv().unwrap();
            assert!(cancelled.load(Ordering::Relaxed));
            Ok(())
        }));
        running.await.unwrap();
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert!(slot.try_acquire().is_err());
        // The integration test exercises real Study admission. Use a test
        // lane here so the parallel runner cannot contend with that route.
        static OTHER_TEST_LANE: Semaphore = Semaphore::const_new(1);
        run(&OTHER_TEST_LANE, DEADLINE, |_, _| Ok(()))
            .await
            .unwrap();
        release.send(()).unwrap();
        let _available = tokio::time::timeout(Duration::from_secs(1), slot.acquire())
            .await
            .unwrap()
            .unwrap();
    }
}
