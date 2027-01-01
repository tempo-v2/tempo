use crate::db::{Database, ReadSetup, READ_SETUP_STEPS};
use anyhow::{Result, ensure};
use rusqlite::{Connection, ErrorCode};
use serde::Serialize;
use std::{
    cell::RefCell,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, SemaphorePermit};

pub(crate) const DEADLINE: Duration = Duration::from_millis(250);
const REQUIRED_DEADLINE: Duration = Duration::from_millis(750);
pub(crate) const VM_BUDGET: u32 = 2_000_000;
const CLOCK_CHECK_INTERVAL: u32 = 1_000;
pub(crate) const MAX_JSON: usize = 2 * 1024 * 1024;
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
    OpeningCorrectionCount,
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
    CoverageGapInspection,
    CoverageExclusions,
    CoverageStudied,
    CoverageApplyReceipt,
    VariantList,
    VariantReplacements,
    VariantPreview,
    VariantCompare,
    VariantSave,
    CurrentStudy,
    OpeningLabel,
    OpeningReceipt,
    OpeningHandoff,
    ContrastPracticeView,
    RepertoireSimilarity,
    RepertoireChoice,
    FeedbackRepertoires,
    ApplicationContext,
    CaptureContext,
    GameFeedback,
    OpeningMissPreview,
    OpeningMissReceipt,
    OpeningPriorityStatus,
    OpeningStudyFocus,
    OpeningStudyFocusAvailability,
    StudyAddition,
    QueueRebuildStatus,
    BookMissStatus,
    BookMissSettings,
    GameSyncSettings,
    CaptureReceipt,
    TacticReceipt,
    Drill,
    DrillPosition,
    GameDeparture,
    CoverageDefaultsSettings,
    OpeningPlaybackSettings,
    RepertoireReviewDisclosure,
    RepertoireReviewScan,
    RepertoireReviewOffers,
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
    OpeningBranchPreview,
    TacticExplanation,
    LessonBackfill,
    TacticFeedback,
    TacticDemonstration,
    TacticForEdit,
    TacticTitle,
    MoveGlyphs,
    MissedTactics,
    TacticalTrends,
    TacticalOpportunities,
    TacticalImpact,
    ImpactDispatch,
    TacticScanStatus,
    RandomGamePuzzle,
    GamePuzzleCollection,
    GamePuzzleArchive,
    OpeningPatterns,
    Spar,
    PastePreview,
    PasteReview,
    PasteDispatch,
    PasteBranches,
    SparReport,
}

const LANES: usize = Reader::SparReport as usize + 1;
static SLOTS: [Semaphore; LANES] = [const { Semaphore::const_new(1) }; LANES];
static DELIVERIES: [Semaphore; LANES] = [const { Semaphore::const_new(2) }; LANES];
static WAITING_ROUTES: [Semaphore; LANES] = [const { Semaphore::const_new(1) }; LANES];

struct ReadExecutor {
    runtime: tokio::runtime::Runtime,
    running: Semaphore,
    waiting: Semaphore,
}

impl ReadExecutor {
    fn new(name: &'static str, workers: usize, waiting: usize) -> Self {
        Self {
            runtime: tokio::runtime::Builder::new_current_thread()
                .thread_name(name)
                .max_blocking_threads(workers)
                .build()
                .expect("build bounded Tempo read executor"),
            running: Semaphore::new(workers),
            waiting: Semaphore::new(waiting),
        }
    }
}

static STUDY_READS: LazyLock<ReadExecutor> =
    LazyLock::new(|| ReadExecutor::new("tempo-read-study", 2, 2));
static INTERACTIVE_READS: LazyLock<ReadExecutor> =
    LazyLock::new(|| ReadExecutor::new("tempo-read-interactive", 4, 8));
static OPTIONAL_READS: LazyLock<ReadExecutor> =
    LazyLock::new(|| ReadExecutor::new("tempo-read-optional", 2, 0));
static BRANCH_PREVIEW_READS: LazyLock<ReadExecutor> =
    LazyLock::new(|| ReadExecutor::new("tempo-read-branch-preview", 1, 0));
static COMMAND_READS: LazyLock<ReadExecutor> =
    LazyLock::new(|| ReadExecutor::new("tempo-read-command", 2, 0));

// Each bounded executor thread can retain one idle read-only handle. A
// request takes ownership until SQLite has physically finished its work.
struct IdleStudyReader {
    path: PathBuf,
    device: u64,
    inode: u64,
    connection: Connection,
}

thread_local! {
    static IDLE_STUDY_READER: RefCell<Option<IdleStudyReader>> = const { RefCell::new(None) };
}

fn acquire_study_reader(path: PathBuf, setup: &ReadSetup) -> Result<IdleStudyReader> {
    let identity = std::fs::metadata(&path)?;
    if let Some(reader) = IDLE_STUDY_READER.take()
        && reader.path == path && reader.device == identity.dev() && reader.inode == identity.ino()
    {
        setup.resolve(&reader.connection)?;
        return Ok(reader);
    }
    Ok(IdleStudyReader {
        connection: Database::read_with_setup(&path, Duration::ZERO, setup)?,
        path,
        device: identity.dev(),
        inode: identity.ino(),
    })
}

pub(crate) async fn drain() {
    // HTTP delivery and background admission have already stopped.
    for (delivery, slot) in DELIVERIES.iter().zip(&SLOTS) {
        let _delivery = delivery.acquire_many(2).await;
        let _physical_reader = slot.acquire().await;
    }
}

impl Reader {
    fn executor(self) -> &'static LazyLock<ReadExecutor> {
        use Reader::*;
        match self {
            OpeningBranchPreview => &BRANCH_PREVIEW_READS,
            CurrentStudy | ApplicationContext => &STUDY_READS,
            Coverage
            | CoverageApplyReceipt
            | VariantSave
            | RepertoireReviewSave
            | OpeningBrowserSaveReceipt
            | OpeningEditStatus
            | OpeningMissReceipt
            | OpeningHandoff
            | StudyAddition
            | TacticReceipt
            | CaptureReceipt => &COMMAND_READS,
            Counts
            | GamesStatus
            | Repertoires
            | GamesArchive
            | GameReplay
            | Openings
            | OpeningForEdit
            | Tactics
            | LichessPacks
            | LichessMembers
            | LichessPlays
            | ProviderSettings
            | OpeningSettings
            | QueueRebuildStatus
            | CoverageGaps
            | CoverageExclusions
            | RepertoireChoice
            | VariantList
            | CaptureContext
            | BookMissSettings
            | GameSyncSettings
            | Drill
            | CoverageDefaultsSettings
            | OpeningPlaybackSettings
            | OpeningBrowser
            | OpeningBrowserConflict
            | OpeningBrowserAnchor
            | MarkedCards
            | TacticForEdit
            | OpeningPatterns | PastePreview | PasteReview | Spar => &INTERACTIVE_READS,
            _ => &OPTIONAL_READS,
        }
    }

    fn is_interactive(self) -> bool {
        let executor = self.executor();
        std::ptr::eq(executor, &STUDY_READS) || std::ptr::eq(executor, &INTERACTIVE_READS)
    }

    pub(crate) fn deadline(self) -> Instant {
        let now = Instant::now();
        #[cfg(test)]
        let _ = READ_BUDGET.try_with(|probe| probe.borrow_mut().0 = Some((self, now)));
        now + if self.is_interactive() {
            REQUIRED_DEADLINE
        } else {
            DEADLINE
        }
    }

    pub(super) fn slot(self) -> &'static Semaphore {
        &SLOTS[self as usize]
    }

    #[cfg(test)]
    pub(super) fn primary_queue_full() -> bool {
        INTERACTIVE_READS.waiting.available_permits() == 0
    }

    fn hides_read_errors(self) -> bool {
        matches!(
            self,
            Self::Counts
                | Self::OpeningCorrectionCount
                | Self::OpeningLabel
                | Self::CoverageDefaultsSettings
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
    let admission = Admission::enqueue(reader, deadline)?;
    admission.project(database, sql_steps, work, project).await
}

#[derive(Debug)]
pub(super) struct ReadDiagnostic {
    reader: Reader,
    stage: &'static str,
    reason: &'static str,
    elapsed_ms: u128,
    queue_ms: u32,
    dispatch_ms: u32,
    open_ms: u32,
    query_ms: u32,
    encode_ms: u32,
    setup_steps: u32,
    sql_steps_sample: u32,
    sqlite_code: i32,
    lane_occupied: bool,
}

impl std::fmt::Display for ReadDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "reader={:?} stage={} reason={} elapsed_ms={} queue_ms={} dispatch_ms={} query_ms={} encode_ms={} setup_steps={} sql_steps_sample={} sqlite_code={} lane_occupied={}",
            self.reader,
            self.stage,
            self.reason,
            self.elapsed_ms,
            self.queue_ms,
            self.dispatch_ms,
            self.query_ms,
            self.encode_ms,
            self.setup_steps,
            self.sql_steps_sample,
            self.sqlite_code,
            self.lane_occupied,
        )
    }
}

// Diagnostics carry fixed facts and never include the projection or SQL text.
struct ReadTrace {
    reader: Reader,
    started: Instant,
    stage: AtomicU8,
    times: [AtomicU32; 5],
    setup_steps: Arc<AtomicU32>,
    steps: AtomicU32,
    sqlite_code: AtomicI32,
}

impl ReadTrace {
    fn new(reader: Reader) -> Option<Arc<Self>> {
        (!std::ptr::eq(reader.executor(), &OPTIONAL_READS)).then(|| {
            Arc::new(Self {
                reader,
                started: Instant::now(),
                stage: AtomicU8::new(0),
                times: Default::default(),
                setup_steps: Arc::default(),
                steps: AtomicU32::new(0),
                sqlite_code: AtomicI32::new(0),
            })
        })
    }

    fn stage(&self, stage: u8) {
        self.times[stage as usize - 1].store(self.millis(), Ordering::Relaxed);
        self.stage.store(stage, Ordering::Relaxed);
    }

    fn millis(&self) -> u32 {
        self.started.elapsed().as_millis().min(u32::MAX as u128) as u32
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

    fn snapshot(&self, reason: &'static str, lane_occupied: bool) -> ReadDiagnostic {
        let elapsed = self.millis();
        let stage = self.stage.load(Ordering::Relaxed) as usize;
        let time = |index: usize| {
            if index <= stage {
                self.times[index - 1].load(Ordering::Relaxed)
            } else {
                elapsed
            }
        };
        ReadDiagnostic {
            reader: self.reader,
            stage: ["queue", "dispatch", "open", "query", "encode", "done"][stage],
            reason,
            elapsed_ms: self.started.elapsed().as_millis(),
            queue_ms: time(1),
            dispatch_ms: time(2).saturating_sub(time(1)),
            open_ms: time(3).saturating_sub(time(2)),
            query_ms: time(4).saturating_sub(time(3)),
            encode_ms: time(5).saturating_sub(time(4)),
            setup_steps: self.setup_steps.load(Ordering::Relaxed),
            sql_steps_sample: self.steps.load(Ordering::Relaxed),
            sqlite_code: self.sqlite_code.load(Ordering::Relaxed),
            lane_occupied,
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static READ_BUDGET: RefCell<(Option<(Reader, Instant)>, Option<(Reader, Instant)>)>;
}

pub(crate) struct Admission {
    reader: Reader,
    delivery: SemaphorePermit<'static>,
    reserved: Option<SemaphorePermit<'static>>,
    deadline: Instant,
    trace: Option<Arc<ReadTrace>>,
}

impl Admission {
    fn enqueue(reader: Reader, deadline: Instant) -> Result<Self> {
        #[cfg(test)]
        let _ = READ_BUDGET.try_with(|probe| probe.borrow_mut().1 = Some((reader, deadline)));
        let trace = ReadTrace::new(reader);
        let permits = if reader.is_interactive() { 1 } else { 2 };
        let delivery = DELIVERIES[reader as usize]
            .try_acquire_many(permits)
            .map_err(|_| {
                observe_read(trace.as_deref(), Duration::ZERO, Duration::ZERO, tempo_activity_wire::Outcome::Busy);
                Self::refused(&trace, "admission_refused", true)
            })?;
        Ok(Self {
            reader,
            delivery,
            reserved: None,
            deadline,
            trace,
        })
    }

    pub(crate) fn expires_at(&self) -> Instant {
        self.deadline
    }

    // Reserve the operation's slot before reading a request body.
    pub fn new(reader: Reader, deadline: Instant) -> Result<Self> {
        let mut admission = Self::enqueue(reader, deadline)?;
        admission.reserved = Some(
            reader
                .slot()
                .try_acquire()
                .map_err(|_| {
                    observe_read(admission.trace.as_deref(), Duration::ZERO, Duration::ZERO, tempo_activity_wire::Outcome::Busy);
                    Self::refused(&admission.trace, "admission_refused", true)
                })?,
        );
        Ok(admission)
    }

    fn refused(
        trace: &Option<Arc<ReadTrace>>,
        reason: &'static str,
        occupied: bool,
    ) -> anyhow::Error {
        let error = anyhow::Error::from(Unavailable);
        match trace {
            Some(trace) => error.context(trace.snapshot(reason, occupied)),
            None => error,
        }
    }

    async fn claim_worker(
        &mut self,
        executor: &'static ReadExecutor,
    ) -> Result<(SemaphorePermit<'static>, SemaphorePermit<'static>)> {
        let slot = self.reader.slot();
        let route = self.reserved.take().or_else(|| slot.try_acquire().ok());
        let route = match (route, executor.running.try_acquire()) {
            (Some(route), Ok(worker)) => return Ok((route, worker)),
            (route, _) => route,
        };
        let _route_waiter = WAITING_ROUTES[self.reader as usize]
            .try_acquire()
            .map_err(|_| Self::refused(&self.trace, "admission_refused", true))?;
        let _waiting = executor
            .waiting
            .try_acquire()
            .map_err(|_| Self::refused(&self.trace, "queue_full", route.is_none()))?;
        tokio::time::timeout_at(self.deadline.into(), async {
            let route = match route {
                Some(route) => route,
                None => slot.acquire().await.map_err(|_| Unavailable)?,
            };
            let worker = executor.running.acquire().await.map_err(|_| Unavailable)?;
            Ok((route, worker))
        })
        .await
        .map_err(|_| Self::refused(&self.trace, "queue_deadline", slot.available_permits() == 0))?
    }

    pub async fn project<T: 'static, U: Send + 'static>(
        mut self,
        database: PathBuf,
        sql_steps: u32,
        work: impl FnOnce(&mut Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
        project: impl FnOnce(T, Instant, Arc<AtomicBool>) -> Result<U> + Send + 'static,
    ) -> Result<U> {
        let reader = self.reader;
        let executor = reader.executor();
        let reuse = matches!(reader, Reader::CurrentStudy | Reader::ApplicationContext | Reader::Counts | Reader::OpeningCorrectionCount);
        let started = Instant::now();
        let (route, worker) = match self.claim_worker(executor).await {
            Ok(permits) => permits,
            Err(error) => {
                observe_read(self.trace.as_deref(), started.elapsed(), Duration::ZERO, tempo_activity_wire::Outcome::Busy);
                return Err(error);
            }
        };
        let wait = started.elapsed();
        let trace = self.trace.clone();
        if let Some(trace) = &trace {
            trace.stage(1);
        }
        let result = run_before(
            executor.runtime.handle(),
            self.deadline,
            move |deadline, cancelled| {
                let _physical = (self.delivery, route, worker);
                if let Some(trace) = &trace {
                    trace.stage(2);
                }
                let on_open_error = |error: anyhow::Error| {
                    if let Some(trace) = &trace {
                        trace.sqlite(&error);
                    }
                    Unavailable
                };
                let setup = ReadSetup {
                    deadline,
                    cancelled: cancelled.clone(),
                    steps: trace.as_ref().map(|trace| trace.setup_steps.clone()).unwrap_or_default(),
                };
                let mut cached = None;
                let mut fresh;
                let db = if reuse {
                    &mut cached.insert(acquire_study_reader(database, &setup).map_err(on_open_error)?).connection
                } else {
                    fresh = Database::read_with_setup(&database, Duration::ZERO, &setup).map_err(on_open_error)?;
                    &mut fresh
                };
                if let Some(trace) = &trace {
                    trace.stage(3);
                }
                let query_budget = sql_steps.min(VM_BUDGET - setup.steps.load(Ordering::Relaxed));
                limit_query_traced(db, deadline, query_budget, cancelled.clone(), trace.clone());
                let stopped = || Instant::now() >= deadline || cancelled.load(Ordering::Relaxed);
                let value = work(db, &stopped).map_err(|error| {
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
                });
                db.progress_handler(0, None::<fn() -> bool>);
                if value.is_ok() && db.is_autocommit() && let Some(cached) = cached {
                    IDLE_STUDY_READER.set(Some(cached));
                }
                let value = value?;
                ensure!(!stopped(), Unavailable);
                if let Some(trace) = &trace {
                    trace.stage(4);
                }
                let result = project(value, deadline, cancelled);
                if result.is_ok()
                    && let Some(trace) = &trace
                {
                    trace.stage(5);
                }
                result
            },
        )
        .await;
        let run = started.elapsed().saturating_sub(wait);
        let outcome = if result.is_ok() { tempo_activity_wire::Outcome::Ok }
            else if Instant::now() >= self.deadline { tempo_activity_wire::Outcome::Timeout }
            else { tempo_activity_wire::Outcome::Failed };
        observe_read(self.trace.as_deref(), wait, run, outcome);
        result.map_err(|error| {
            let Some(trace) = &self.trace else {
                return error;
            };
            let reason = if error.is::<Unavailable>() {
                if Instant::now() >= self.deadline {
                    "deadline"
                } else if trace.setup_steps.load(Ordering::Relaxed) >= READ_SETUP_STEPS {
                    "setup_budget"
                } else if trace.steps.load(Ordering::Relaxed) >= sql_steps.min(
                    VM_BUDGET.saturating_sub(trace.setup_steps.load(Ordering::Relaxed))) {
                    "sql_budget"
                } else {
                    "unavailable"
                }
            } else if error.is::<rusqlite::Error>() {
                "work_error"
            } else {
                return error;
            };
            error.context(trace.snapshot(reason, reader.slot().available_permits() == 0))
        })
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

async fn run_before<T: Send + 'static>(
    runtime: &tokio::runtime::Handle,
    deadline: Instant,
    work: impl FnOnce(Instant, Arc<AtomicBool>) -> Result<T> + Send + 'static,
) -> Result<T> {
    ensure!(Instant::now() < deadline, Unavailable);
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = cancelled.clone();
    let mut task = runtime.spawn_blocking(move || {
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
pub(crate) async fn optional_read_fixture() -> Result<tokio::sync::MutexGuard<'static, ()>> {
    let guard = crate::db::interactive::study::CURRENT_STUDY_TEST.lock().await;
    // Dropping a fixture signals its workers. Wait for both physical permits
    // before the next fixture makes assertions about immediate admission.
    let workers = OPTIONAL_READS.running.acquire_many(2);
    drop(tokio::time::timeout(Duration::from_secs(1), workers).await??);
    Ok(guard)
}

#[cfg(test)]
pub(crate) async fn hold_optional_projections(
    database: &std::path::Path,
) -> Result<Vec<tokio::sync::oneshot::Sender<()>>> {
    let guard = Arc::new(optional_read_fixture().await?);
    let mut releases = Vec::new();
    for reader in [Reader::OpeningLabel, Reader::CoverageStudied] {
        let (release, _) = hold_projection(database, reader, guard.clone(), Duration::from_secs(6)).await?;
        releases.push(release);
    }
    Ok(releases)
}

#[cfg(test)]
pub(crate) async fn hold_projection(
    database: &std::path::Path,
    reader: Reader,
    ownership: impl Send + 'static,
    timeout: Duration,
) -> Result<(tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<Result<()>>)> {
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, held) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(project_before(
        reader,
        database.to_owned(),
        Instant::now() + timeout,
        VM_BUDGET,
        move |_, _| {
            let _ = started.send(());
            let _ = held.blocking_recv();
            Ok(())
        },
        // The physical worker owns this closure even after delivery times out.
        move |value, _, _| {
            let _ownership = ownership;
            Ok(value)
        },
    ));
    tokio::time::timeout(Duration::from_secs(1), running).await??;
    Ok((release, task))
}

fn observe_read(trace: Option<&ReadTrace>, wait: Duration, run: Duration, mut outcome: tempo_activity_wire::Outcome) {
    use tempo_activity_wire::{emit, millis, Event, Operation, Outcome, Timing};
    let sql = trace.map(|trace| trace.snapshot("activity", false));
    let sqlite_code = sql.as_ref().map_or(0, |view| view.sqlite_code);
    if matches!(sqlite_code & 255, 5 | 6) { outcome = Outcome::Busy; }
    emit(Event::Timing(Timing {
        operation: Operation::DatabaseRead, outcome,
        wait_ms: sql.as_ref().map_or(millis(wait), |view| view.queue_ms),
        run_ms: sql.as_ref().map_or(millis(run), |view| view.query_ms),
        dispatch_ms: sql.as_ref().map_or(0, |view| view.dispatch_ms),
        open_ms: sql.as_ref().map_or(0, |view| view.open_ms),
        encode_ms: sql.as_ref().map_or(0, |view| view.encode_ms),
        steps: sql.as_ref().map_or(0, |view| view.sql_steps_sample), sqlite_code,
    }));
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

    #[tokio::test]
    async fn timed_out_fixture_keeps_ownership_until_physical_release() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("fixture.sqlite3");
        let _db = Database::init(&path)?;
        let _suite = optional_read_fixture().await?;
        let ownership = Arc::new(tokio::sync::Mutex::new(()));
        let guard = ownership.clone().lock_owned().await;
        let (release, task) = hold_projection(
            &path, Reader::OpeningLabel, guard, Duration::from_millis(250),
        ).await?;
        let result = tokio::time::timeout(Duration::from_secs(1), task).await??;
        assert!(result.unwrap_err().is::<Unavailable>());
        assert!(ownership.try_lock().is_err());
        assert!(Reader::OpeningLabel.slot().try_acquire().is_err());
        release.send(()).unwrap();
        let _guard = tokio::time::timeout(Duration::from_secs(1), ownership.lock()).await?;
        drop(tokio::time::timeout(Duration::from_secs(1), Reader::OpeningLabel.slot().acquire()).await??);
        Ok(())
    }

    #[tokio::test]
    async fn cold_setup_is_budgeted_before_opening_patterns() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("patterns.sqlite3");
        let db = Database::init(&path)?;
        let query: crate::opening_patterns::Query = serde_json::from_value(serde_json::json!({
            "dataset": crate::db::dataset(&db)?, "repertoire": "a".repeat(64),
            "color": "white", "days": 30,
        }))?;
        let reader = Reader::OpeningPatterns;
        let admission = Admission::enqueue(reader, reader.deadline())?;
        let trace = admission.trace.clone().unwrap();
        let report = admission.project(path.clone(), 5_000,
            move |db, _| crate::opening_patterns::read(&db.transaction()?, &[], query), |value, _, _| Ok(value)).await?;
        assert_eq!(report["rows"], serde_json::json!([]));
        let measured = trace.snapshot("test", false);
        assert!(measured.setup_steps > 0 && measured.setup_steps < READ_SETUP_STEPS);
        assert!(measured.sql_steps_sample < 5_000);

        // A larger schema must stop at the setup limit before the consumer starts.
        let mut ddl = String::new();
        for index in 0..4_096 {
            ddl.push_str(&format!("CREATE VIEW probe_{index} AS SELECT 1;"));
        }
        db.execute_batch(&ddl)?;
        let admission = Admission::enqueue(reader, Instant::now() + Duration::from_secs(5))?;
        let trace = admission.trace.clone().unwrap();
        let failure = admission.project(path, 5_000,
            |_, _| panic!("oversized schema reached the query"),
            |_: (), _, _| Ok(())).await.unwrap_err();
        assert!(failure.is::<Unavailable>());
        assert_eq!(trace.setup_steps.load(Ordering::Relaxed), READ_SETUP_STEPS);
        assert_eq!(trace.steps.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn setup_checks_cancellation_on_reused_connections() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("reader.sqlite3");
        Database::init(&path)?;
        let setup = ReadSetup {
            deadline: Instant::now() + Duration::from_secs(2),
            cancelled: Arc::default(),
            steps: Arc::default(),
        };
        let reader = acquire_study_reader(path.clone(), &setup)?;
        IDLE_STUDY_READER.set(Some(reader));
        setup.cancelled.store(true, Ordering::Relaxed);
        assert!(acquire_study_reader(path.clone(), &setup).is_err());
        assert!(IDLE_STUDY_READER.take().is_none());
        let expired = ReadSetup { deadline: Instant::now(), cancelled: Arc::default(), steps: Arc::default() };
        assert!(Database::read_with_setup(&path, Duration::ZERO, &expired).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn study_reader_reuses_idle_handles_and_releases_snapshots() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("study.sqlite3");
        let db = Database::init(&path)?;
        db.execute_batch("CREATE TABLE read_probe(value INTEGER); INSERT INTO read_probe VALUES(1);")?;

        let mut reused = false;
        for value in 2..=10 {
            db.execute("UPDATE read_probe SET value=?1", [value])?;
            let (cache_size, observed) = read_value(Reader::CurrentStudy, path.clone(), |read, _| {
                let size: i64 = read.pragma_query_value(None, "cache_size", |row| row.get(0))?;
                read.pragma_update(None, "cache_size", -1337)?;
                let tx = read.transaction()?;
                Ok((size, tx.query_row("SELECT value FROM read_probe", [], |row| row.get::<_, i64>(0))?))
            }).await?;
            reused |= cache_size == -1337;
            assert_eq!(observed, value);
        }
        assert!(reused, "the real Study executor must reuse an idle SQLite reader");
        db.execute("UPDATE read_probe SET value=11", [])?;
        assert_eq!(read_value(Reader::CurrentStudy, path, |read, _| {
            Ok(read.query_row("SELECT value FROM read_probe", [], |row| row.get::<_, i64>(0))?)
        }).await?, 11);
        Ok(())
    }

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
    async fn timed_out_work_keeps_slot_until_worker_exits() -> Result<()> {
        check_cancelled_delivery(false).await
    }

    #[tokio::test]
    async fn dropped_caller_does_not_release_a_running_read() -> Result<()> {
        check_cancelled_delivery(true).await
    }

    async fn check_cancelled_delivery(drop_caller: bool) -> Result<()> {
        use crate::db::interactive::{queries, study};
        use futures_util::FutureExt;

        let _admission = optional_read_fixture().await?;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("delivery.sqlite3");
        let dataset = crate::db::dataset(&Database::init(&path)?)?;
        let reader = Reader::OpeningLabel;
        let (started, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let (observed, cancelled_by_caller) = oneshot::channel();
        // Block the physical projection after the real reader opens and queries SQLite.
        let call = tokio::spawn(project_before(
            reader,
            path.clone(),
            reader.deadline(),
            VM_BUDGET,
            |db, _| crate::db::dataset(db),
            move |value, _, cancelled| {
                let _ = started.send(value);
                held.blocking_recv()?;
                let _ = observed.send(cancelled.load(Ordering::Relaxed));
                Ok(())
            },
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), running).await??,
            dataset
        );
        if drop_caller {
            call.abort();
            assert!(call.await.unwrap_err().is_cancelled());
        } else {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), call)
                    .await??
                    .unwrap_err()
                    .is::<Unavailable>()
            );
        }

        assert!(reader.slot().try_acquire().is_err());
        assert!(OPTIONAL_READS.running.try_acquire_many(2).is_err());
        let label = study::opening_label(path.clone());
        let request = || {
            label.execute(crate::opening_line::RunQuery {
                dataset: dataset.clone(),
                run: 1,
            })
        };
        let refused = request()
            .now_or_never()
            .expect("optional reads cannot queue");
        assert!(refused.unwrap_err().is::<Unavailable>());
        assert_eq!(
            queries::application_context(path).read().await?.dataset,
            dataset
        );

        release.send(()).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(1), cancelled_by_caller).await??);
        drop(tokio::time::timeout(Duration::from_secs(1), reader.slot().acquire()).await??);
        assert_eq!(request().await?, b"null");
        Ok(())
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
}
