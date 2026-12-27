//! Optional Activity projection. Only fixed observations enter this module.
use axum::{
    Extension,
    extract::Query,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixDatagram,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
    time::{Duration, Instant},
};
use tempo_activity_wire::{
    EngineBacklog, Event, MESSAGE_BYTES, Operation, Outcome, Progress, ProgressState, Source, Timing,
};

const COHORTS: usize = 128;
const MINUTES: usize = 60;
type CohortKey = (Operation, i64, i64);
struct PublishedSnapshot {
    second: u64,
    bytes: axum::body::Bytes,
}
type Published = Arc<RwLock<Option<PublishedSnapshot>>>;

#[derive(Default)]
struct Identity {
    dataset: AtomicPtr<String>,
    changed: AtomicBool,
}

impl Identity {
    fn observe(&self, dataset: &str) {
        let mut current = self.dataset.load(Ordering::Acquire);
        if current.is_null() {
            let proposed = Box::into_raw(Box::new(dataset.to_owned()));
            match self.dataset.compare_exchange(
                current,
                proposed,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(installed) => {
                    // The unpublished allocation still belongs solely to this caller.
                    unsafe { drop(Box::from_raw(proposed)) };
                    current = installed;
                }
            }
        }
        // Publication installs one immutable allocation. It is never replaced and
        // outlives every borrow of Identity.
        if unsafe { &*current } != dataset {
            self.changed.store(true, Ordering::Release);
        }
    }

    fn dataset(&self) -> Option<&str> {
        // The pointer is either null or the immutable allocation owned by self.
        unsafe { self.dataset.load(Ordering::Acquire).as_ref() }.map(String::as_str)
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        let installed = *self.dataset.get_mut();
        if !installed.is_null() {
            // Last owner, so no caller can hold a reference into the allocation.
            unsafe { drop(Box::from_raw(installed)) };
        }
    }
}

#[derive(Clone)]
pub(crate) struct View {
    identity: Arc<Identity>,
    started: Instant,
    snapshot: Published,
}

impl View {
    pub(crate) fn observe_dataset(&self, dataset: &str) {
        self.identity.observe(dataset);
    }
}

pub(crate) struct Collector {
    pub view: View,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    _registration: tempo_activity_wire::Registration,
}

#[derive(Deserialize)]
pub(crate) struct Address {
    dataset: String,
}

pub(crate) async fn read(
    view: Option<Extension<View>>,
    Query(address): Query<Address>,
) -> Response {
    let Some(Extension(view)) = view else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match view.identity.dataset() {
        None => return StatusCode::PRECONDITION_REQUIRED.into_response(),
        Some(dataset) if dataset != address.dataset => {
            return StatusCode::CONFLICT.into_response();
        }
        Some(_) => {}
    }
    let snapshot = match view.snapshot.try_read() {
        Ok(snapshot) => snapshot
            .as_ref()
            .map(|snapshot| (snapshot.second, snapshot.bytes.clone())),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let Some((second, bytes)) = snapshot else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if view.identity.changed.load(Ordering::Acquire) {
        return StatusCode::CONFLICT.into_response();
    }
    if elapsed_seconds(view.started).saturating_sub(second) > 10 {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    (
        [
            (axum::http::header::CONTENT_TYPE, "application/json"),
            (axum::http::header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response()
}

struct Socket {
    path: PathBuf,
    io: UnixDatagram,
}

impl Socket {
    fn bind(database: &Path) -> Option<Self> {
        let path = tempo_activity_wire::socket_path(database);
        let directory = std::fs::symlink_metadata(path.parent()?).ok()?;
        if !directory.is_dir()
            || directory.mode() & 0o777 != 0o700
            || directory.uid() != std::fs::metadata(database).ok()?.uid()
        {
            return None;
        }
        // The server already holds the exclusive database lifecycle lock.
        if let Ok(old) = std::fs::symlink_metadata(&path) {
            if !old.file_type().is_socket() || old.uid() != directory.uid() {
                return None;
            }
            std::fs::remove_file(&path).ok()?;
        }
        let io = UnixDatagram::bind(&path).ok()?;
        let socket = Self { path, io };
        socket.io.set_nonblocking(true).ok()?;
        Some(socket)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn elapsed_seconds(start: Instant) -> u64 {
    start.elapsed().as_secs()
}

impl Collector {
    pub(crate) fn start(database: &Path) -> Option<Self> {
        let (registration, inbox) = tempo_activity_wire::register()?;
        let database = database.to_owned();
        let started = Instant::now();
        let snapshot = Arc::new(RwLock::new(None));
        let published = snapshot.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::Builder::new()
            .name("tempo-activity".into())
            .spawn(move || {
                let mut socket = None;
                let mut state = State::default();
                let mut published_second = None;
                while !stopping.load(Ordering::Relaxed) {
                    let second = elapsed_seconds(started);
                    if published_second != Some(second) {
                        if socket.is_none() {
                            socket = Socket::bind(&database);
                        }
                        state.expire(second);
                        state.accept(
                            second,
                            tempo_activity_wire::heartbeat(Source::Server),
                            false,
                        );
                        let mut snapshot = state.snapshot(second);
                        let mut payload = serde_json::to_vec(&snapshot).unwrap_or_default();
                        while payload.len() > 256 * 1024 && !snapshot.history.is_empty() {
                            snapshot.truncated = true;
                            let remove = snapshot.history.len().min(8);
                            snapshot.history.drain(..remove);
                            payload = serde_json::to_vec(&snapshot).unwrap_or_default();
                        }
                        if !payload.is_empty()
                            && payload.len() <= 256 * 1024
                            && let Ok(mut published) = published.try_write()
                        {
                            *published = Some(PublishedSnapshot {
                                second,
                                bytes: payload.into(),
                            });
                            published_second = Some(second);
                        }
                    }
                    for event in inbox.try_iter().take(256) {
                        state.accept(second, event, false);
                    }
                    if let Some(socket) = &socket {
                        let mut bytes = [0; MESSAGE_BYTES + 1];
                        for _ in 0..256 {
                            let Ok(length) = socket.io.recv(&mut bytes) else {
                                break;
                            };
                            if length <= MESSAGE_BYTES
                                && let Ok(event) = serde_json::from_slice(&bytes[..length])
                            {
                                state.accept(second, event, true);
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            })
            .ok()?;
        Some(Self {
            view: View {
                identity: Arc::new(Identity::default()),
                started,
                snapshot,
            },
            stop,
            thread: Some(thread),
            _registration: registration,
        })
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone, Default, Serialize)]
struct Snapshot {
    second: u64,
    truncated: bool,
    progress: Vec<Rollup>,
    stockfish_backlog: Option<EngineBacklog>,
    services: Vec<Service>,
    history: Vec<Minute>,
    producers: Vec<Producer>,
}

#[derive(Clone, Serialize)]
struct Producer {
    source: Source,
    pid: u32,
    dropped: u64,
    stale: bool,
    cpu_percent: Option<u64>,
    reaped_cpu_ms: Option<u64>,
    recent_child_cpu_percent: Option<u64>,
    engine_queue: tempo_activity_wire::EngineQueue,
    #[serde(skip_serializing_if = "Option::is_none")]
    stockfish_cache: Option<tempo_activity_wire::StockfishCache>,
    #[serde(skip)]
    cpu_ms: Option<u64>,
    #[serde(skip)]
    active: [u64; 4],
}

#[derive(Clone, Copy, Default, Serialize)]
struct Totals {
    calls: u64,
    failed: u64,
    busy: u64,
    wait_ms: u64,
    run_ms: u64,
    dispatch_ms: u64,
    open_ms: u64,
    encode_ms: u64,
    max_wait_ms: u32,
    max_run_ms: u32,
    sql_steps: u64,
    last_sqlite_code: i32,
}

impl Totals {
    fn add(&mut self, timing: Timing) {
        self.calls += 1;
        self.failed += u64::from(!matches!(timing.outcome, Outcome::Ok | Outcome::Handled));
        self.busy += u64::from(timing.outcome == Outcome::Busy);
        self.wait_ms += u64::from(timing.wait_ms);
        self.run_ms += u64::from(timing.run_ms);
        self.dispatch_ms += u64::from(timing.dispatch_ms);
        self.open_ms += u64::from(timing.open_ms);
        self.encode_ms += u64::from(timing.encode_ms);
        self.max_wait_ms = self.max_wait_ms.max(timing.wait_ms);
        self.max_run_ms = self.max_run_ms.max(timing.run_ms);
        self.sql_steps += u64::from(timing.steps);
        if timing.sqlite_code != 0 {
            self.last_sqlite_code = timing.sqlite_code;
        }
    }
}

#[derive(Clone, Copy, Serialize)]
struct Descriptor {
    category: &'static str,
    name: &'static str,
    file: &'static str,
    symbol: &'static str,
}

fn describe(operation: Operation) -> Descriptor {
    let (category, name, file, symbol) = match operation {
        Operation::MateScan => (
            "Tactic Detection",
            "Mate detection",
            "src/jobs.rs",
            "jobs::detector_turn",
        ),
        Operation::MaterialScan => (
            "Tactic Detection",
            "Material detection (including forks)",
            "src/jobs.rs",
            "jobs::detector_turn",
        ),
        Operation::ForkScan => (
            "Tactic Detection",
            "Knight-fork detection",
            "src/jobs.rs",
            "jobs::detector_turn",
        ),
        Operation::CaptureScan => (
            "Tactic Detection",
            "Capture detection",
            "src/jobs.rs",
            "jobs::detector_turn",
        ),
        Operation::PinScan => (
            "Tactic Detection",
            "Pin detection",
            "src/jobs.rs",
            "jobs::detector_turn",
        ),
        Operation::SkewerScan => (
            "Tactic Detection",
            "Skewer detection",
            "src/jobs.rs",
            "jobs::detector_turn",
        ),
        Operation::DiscoveryScan => (
            "Tactic Detection",
            "Discovered attacks and checks",
            "src/jobs.rs",
            "jobs::detector_turn",
        ),
        Operation::OpeningScan => (
            "Other Tempo Services",
            "Opening feedback",
            "src/jobs.rs",
            "jobs::detector_turn",
        ),
        Operation::Stockfish => (
            "Stockfish",
            "Engine search",
            "stockfish-analysis/src/lib.rs",
            "Stockfish::run_positions",
        ),
        Operation::StockfishAdmission => (
            "Stockfish",
            "Worker admission",
            "stockfish-analysis/src/bin/tempo-tactic-worker.rs",
            "tempo_tactic_worker::try_engine_admission",
        ),
        Operation::StockfishCacheLookupDelivery => (
            "Stockfish",
            "Cache lookup delivery",
            "stockfish-analysis/src/lib.rs",
            "Stockfish::run_positions",
        ),
        Operation::StockfishCacheWriteDelivery => (
            "Stockfish",
            "Cache write delivery",
            "stockfish-analysis/src/lib.rs",
            "Stockfish::run_positions",
        ),
        Operation::StockfishCacheOpen => (
            "Stockfish",
            "Cache open",
            "src/stockfish_cache.rs",
            "Partition::open_writer / Partition::get",
        ),
        Operation::StockfishCacheLookup => (
            "Stockfish",
            "Cache lookup",
            "src/stockfish_cache.rs",
            "stockfish_cache::serve",
        ),
        Operation::StockfishCacheWrite => (
            "Stockfish",
            "Cache write",
            "src/stockfish_cache.rs",
            "stockfish_cache::serve",
        ),
        Operation::StockfishCacheRestart => (
            "Stockfish",
            "Cache restart delay",
            "src/stockfish_cache.rs",
            "stockfish_cache::run_supervisor",
        ),
        Operation::ScanJobAdmission => (
            "Tactic Detection",
            "Game scan jobs queued",
            "src/job_store.rs",
            "start_archive_scan",
        ),
        Operation::ScanGameAdmission => (
            "Tactic Detection",
            "Game scan assignments queued",
            "src/job_store.rs",
            "record_archive_result",
        ),
        Operation::QualificationFindingAdmission => (
            "Stockfish",
            "Findings queued for qualification",
            "src/game_pipeline.rs",
            "apply_detector_in",
        ),
        Operation::QualificationSearchAdmission => (
            "Stockfish",
            "Searches queued for qualification",
            "src/capture_publication/simplest.rs",
            "record_collection",
        ),
        Operation::DatabaseRead => (
            "Database",
            "Database reads",
            "src/optional_read.rs",
            "Admission::project",
        ),
        Operation::DatabaseWrite => (
            "Database",
            "Writer admission and apply",
            "src/writer.rs",
            "Writer::start_joinable",
        ),
        Operation::DatabaseWriteOutcome => (
            "Database",
            "Writer outcomes",
            "src/writer.rs",
            "writer::deliver",
        ),
        Operation::DatabaseCommit => (
            "Database",
            "SQLite commit",
            "src/writer.rs",
            "bounded_transaction",
        ),
        Operation::DailyModel => (
            "Model Analysis",
            "Daily queue model",
            "src/daily_forecast.rs",
            "daily_forecast::worker_turn",
        ),
        Operation::CoverageModel => (
            "Model Analysis",
            "Coverage model",
            "src/coverage/scan.rs",
            "coverage::scan::evaluate",
        ),
        Operation::OpeningModel => (
            "Model Analysis",
            "Opening model",
            "src/opening_maia.rs",
            "opening_maia::evaluate",
        ),
        Operation::OpeningModelAdmission => (
            "Model Analysis",
            "Opening model admission",
            "src/opening_maia.rs",
            "opening_maia::read_before_deadline",
        ),
        Operation::OpeningPreparation => (
            "Other Tempo Services",
            "Opening branch preparation",
            "src/opening_study_branches.rs",
            "opening_study_branches::start",
        ),
        Operation::DailyPreparation => (
            "Other Tempo Services",
            "Daily Study preparation",
            "src/daily_store.rs",
            "daily_store::run",
        ),
        Operation::OpeningPatterns => (
            "Other Tempo Services",
            "Opening pattern preparation",
            "src/opening_patterns.rs",
            "opening_patterns::turn",
        ),
        Operation::NightlyGaps => (
            "Other Tempo Services",
            "Nightly coverage gaps",
            "src/application.rs",
            "application::nightly_priority_gaps",
        ),
        Operation::BookRecovery => (
            "Other Tempo Services",
            "Game opening recovery",
            "src/book_miss.rs",
            "book_miss::recover",
        ),
        Operation::BookCueRefresh => (
            "Other Tempo Services",
            "Game opening cue refresh",
            "src/book_miss.rs",
            "book_miss::refresh_departures",
        ),
        Operation::OpeningReplyEdit => (
            "Other Tempo Services",
            "Opening reply edits",
            "src/opening_reply_job.rs",
            "opening_reply_job::work",
        ),
        Operation::PayloadReclaim => (
            "Other Tempo Services",
            "Games staging maintenance",
            "src/uploads.rs",
            "Staging::start_joinable",
        ),
        Operation::GamesTurn => (
            "Other Tempo Services",
            "Games worker",
            "src/jobs.rs",
            "jobs::worker",
        ),
        Operation::Http => (
            "Other Tempo Services",
            "Browser API",
            "src/main.rs",
            "observe_browser_request",
        ),
        Operation::StudyApi => (
            "Other Tempo Services",
            "Study",
            "src/main.rs",
            "browser_routes",
        ),
        Operation::StudyNext => (
            "Other Tempo Services",
            "Study Next",
            "src/main.rs",
            "next_review",
        ),
        Operation::StudyDecision => (
            "Other Tempo Services",
            "Study decision",
            "src/main.rs",
            "observe_browser_request",
        ),
        Operation::StudyAddition => (
            "Other Tempo Services",
            "Study Add More",
            "src/main.rs",
            "add_study_new",
        ),
        Operation::StudyAdditionReceipt => (
            "Other Tempo Services",
            "Study Add More receipt",
            "src/main.rs",
            "study_add_new_status",
        ),
        Operation::GamesApi => (
            "Other Tempo Services",
            "Games",
            "src/main.rs",
            "browser_routes",
        ),
        Operation::TacticsApi => (
            "Other Tempo Services",
            "Tactics",
            "src/main.rs",
            "browser_routes",
        ),
        Operation::OpeningsApi => (
            "Other Tempo Services",
            "Openings",
            "src/main.rs",
            "browser_routes",
        ),
        Operation::DrillApi => ("Other Tempo Services", "Drill", "src/drill.rs", "routes"),
        Operation::SettingsApi => (
            "Other Tempo Services",
            "Settings",
            "src/main.rs",
            "browser_routes",
        ),
    };
    Descriptor {
        category,
        name,
        file,
        symbol,
    }
}

#[derive(Clone, Serialize)]
struct Service {
    #[serde(flatten)]
    descriptor: Descriptor,
    #[serde(flatten)]
    recent: Totals,
    active: Option<u64>,
    child_cpu_percent: Option<u64>,
}

#[derive(Clone, Default, Serialize)]
struct Minute {
    minute: u64,
    operations: BTreeMap<Operation, Totals>,
    cpu_peak_percent: BTreeMap<Source, u64>,
    child_cpu_peak_percent: BTreeMap<Operation, u64>,
    enqueued: BTreeMap<Operation, u64>,
}

struct Cohort {
    value: Progress,
    first: u64,
    baseline: u64,
    seen: u64,
    advanced: u64,
    paused: u64,
}

#[derive(Clone, Serialize)]
struct Rollup {
    #[serde(flatten)]
    descriptor: Descriptor,
    version: i64,
    completed: u64,
    total: Option<u64>,
    eta_seconds: Option<u64>,
    state: &'static str,
    cohorts: usize,
}

#[derive(Default)]
struct State {
    cohorts: BTreeMap<CohortKey, Cohort>,
    history: VecDeque<Minute>,
    producers: BTreeMap<Source, (u64, Producer)>,
    truncated_until: u64,
    stockfish_backlog: Option<(u64, EngineBacklog)>,
    children: BTreeMap<(Source, Operation, u32), ChildCpu>,
}

struct ChildCpu {
    identity: u64,
    second: u64,
    nanos: u64,
    percent: Option<u64>,
}

#[cfg(target_os = "macos")]
fn child_cpu(pid: u32, parent: u32) -> Option<(u64, u64)> {
    let mut bsd = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v0>::uninit();
    let pid = i32::try_from(pid).ok()?;
    // Both calls write only to the supplied buffers. Require a complete result
    // and the current parent before treating a PID as a supervised child.
    let (bsd, usage) = unsafe {
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        if libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            bsd.as_mut_ptr().cast(),
            size,
        ) != size
            || libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, usage.as_mut_ptr().cast()) != 0
        {
            return None;
        }
        (bsd.assume_init(), usage.assume_init())
    };
    (bsd.pbi_ppid == parent).then_some((
        usage.ri_proc_start_abstime,
        usage.ri_user_time.saturating_add(usage.ri_system_time),
    ))
}

#[cfg(not(target_os = "macos"))]
fn child_cpu(_pid: u32, _parent: u32) -> Option<(u64, u64)> {
    None
}

impl State {
    fn expire(&mut self, second: u64) {
        self.cohorts
            .retain(|_, cohort| second.saturating_sub(cohort.seen) < 3600);
        self.history
            .retain(|minute| second / 60 - minute.minute < MINUTES as u64);
    }

    fn heartbeat(
        &mut self,
        second: u64,
        source: Source,
        pid: u32,
        dropped: u64,
        cpu_ms: Option<u64>,
        reaped_cpu_ms: Option<u64>,
        active: [u64; 4],
        children: [[u32; 2]; 8],
        engine_queue: tempo_activity_wire::EngineQueue,
        stockfish_cache: Option<tempo_activity_wire::StockfishCache>,
    ) {
        let previous = self.producers.get(&source);
        let cpu_percent = previous.and_then(|(seen, old)| {
            if old.pid != pid || *seen >= second {
                return None;
            }
            Some(cpu_ms?.checked_sub(old.cpu_ms?)? / (10 * (second - *seen)))
        });
        let recent_child_cpu_percent = previous.and_then(|(seen, old)| {
            if old.pid != pid || *seen >= second {
                return None;
            }
            Some(reaped_cpu_ms?.checked_sub(old.reaped_cpu_ms?)? / (10 * (second - *seen)))
        });
        let mut current = BTreeMap::new();
        for [index, child] in children {
            let Some(operation) = tempo_activity_wire::physical_operation(index) else {
                continue;
            };
            if !matches!(
                (source, operation),
                (
                    Source::Server,
                    Operation::OpeningModel | Operation::CoverageModel
                ) | (Source::TacticWorker | Source::GlyphWorker, Operation::Stockfish)
                    | (Source::DailyQueue, Operation::DailyModel)
            ) {
                continue;
            }
            let key = (source, operation, child);
            if let Some((identity, nanos)) = child_cpu(child, pid) {
                let percent = self.children.get(&key).and_then(|old| {
                    if old.identity != identity || second <= old.second {
                        return None;
                    }
                    Some(nanos.checked_sub(old.nanos)? / (10_000_000 * (second - old.second)))
                });
                current.insert(
                    key,
                    ChildCpu {
                        identity,
                        nanos,
                        second,
                        percent,
                    },
                );
            }
        }
        self.children.retain(|(owner, _, _), _| *owner != source);
        let minute = self.minute(second);
        if let Some(percent) = cpu_percent {
            let peak = minute.cpu_peak_percent.entry(source).or_default();
            *peak = (*peak).max(percent);
        }
        let mut live_cpu = BTreeMap::new();
        for ((_, operation, _), sample) in &current {
            if let Some(percent) = sample.percent {
                *live_cpu.entry(*operation).or_insert(0u64) += percent;
            }
        }
        for (operation, percent) in live_cpu {
            let peak = minute.child_cpu_peak_percent.entry(operation).or_default();
            *peak = (*peak).max(percent);
        }
        self.children.extend(current);
        self.producers.insert(
            source,
            (
                second,
                Producer {
                    source,
                    pid,
                    dropped,
                    stale: false,
                    cpu_percent,
                    cpu_ms,
                    reaped_cpu_ms,
                    recent_child_cpu_percent,
                    engine_queue,
                    stockfish_cache: (source == Source::StockfishCache)
                        .then_some(stockfish_cache)
                        .flatten(),
                    active,
                },
            ),
        );
    }

    fn accept(&mut self, second: u64, event: Event, external: bool) {
        match event {
            Event::Heartbeat {
                source,
                pid,
                dropped,
                cpu_ms,
                reaped_cpu_ms,
                engine_queue,
                stockfish_cache,
                active,
                children,
            } if external == (source != Source::Server) => {
                self.heartbeat(
                    second,
                    source,
                    pid,
                    dropped,
                    cpu_ms,
                    reaped_cpu_ms,
                    active,
                    children,
                    engine_queue,
                    stockfish_cache,
                );
            }
            Event::Heartbeat { .. } => {}
            Event::Enqueued { operation, units }
                if !external || operation == Operation::Stockfish =>
            {
                let count = self.minute(second).enqueued.entry(operation).or_default();
                *count = count.saturating_add(units);
            }
            Event::Enqueued { .. } => {}
            Event::EngineBacklog(backlog) => {
                if !external {
                    self.stockfish_backlog = Some((second, backlog));
                }
            }
            Event::Timing(timing) => {
                if external
                    && !matches!(
                        timing.operation,
                        Operation::Stockfish
                            | Operation::StockfishAdmission
                            | Operation::StockfishCacheLookupDelivery
                            | Operation::StockfishCacheWriteDelivery
                            | Operation::StockfishCacheOpen
                            | Operation::StockfishCacheLookup
                            | Operation::StockfishCacheWrite
                            | Operation::DailyModel
                    )
                {
                    return;
                }
                self.minute(second)
                    .operations
                    .entry(timing.operation)
                    .or_default()
                    .add(timing);
            }
            Event::Progress(value) if !external => {
                if value.total.is_some_and(|total| value.completed > total) {
                    return;
                }
                let key = (value.operation, value.version, value.cohort);
                if let Some(old) = self.cohorts.get_mut(&key) {
                    if value.sequence <= old.value.sequence {
                        return;
                    }
                    if old.value.scope != value.scope {
                        *old = Cohort {
                            value,
                            first: second,
                            baseline: value.completed,
                            seen: second,
                            advanced: second,
                            paused: 0,
                        };
                        return;
                    }
                    if value.completed < old.value.completed {
                        return;
                    }
                    if old.value.total != value.total {
                        old.first = second;
                        old.baseline = value.completed;
                        old.paused = 0;
                    } else if old.value.state == ProgressState::Paused {
                        old.paused += second.saturating_sub(old.seen);
                    }
                    if value.completed > old.value.completed {
                        old.advanced = second;
                    }
                    old.seen = second;
                    old.value = value;
                } else {
                    if self.cohorts.len() == COHORTS {
                        let retired = self
                            .cohorts
                            .iter()
                            .filter(|(_, cohort)| {
                                matches!(
                                    cohort.value.state,
                                    ProgressState::Done | ProgressState::Failed
                                )
                            })
                            .min_by_key(|(_, cohort)| cohort.seen)
                            .map(|(&key, _)| key);
                        if let Some(retired) = retired {
                            self.cohorts.remove(&retired);
                        } else {
                            self.truncated_until = second.saturating_add(60);
                            return;
                        }
                    }
                    self.cohorts.insert(
                        key,
                        Cohort {
                            value,
                            first: second,
                            baseline: value.completed,
                            seen: second,
                            advanced: second,
                            paused: 0,
                        },
                    );
                }
            }
            Event::Progress(_) => {}
        }
    }

    fn minute(&mut self, second: u64) -> &mut Minute {
        if self
            .history
            .back()
            .is_none_or(|minute| minute.minute != second / 60)
        {
            self.history.push_back(Minute {
                minute: second / 60,
                ..Minute::default()
            });
            while self.history.len() > MINUTES {
                self.history.pop_front();
            }
        }
        self.history.back_mut().expect("minute was just installed")
    }

    fn child_percent(&self, operation: Operation, second: u64) -> Option<u64> {
        self.children
            .iter()
            .filter(|((_, candidate, _), sample)| {
                *candidate == operation && second.saturating_sub(sample.second) <= 8
            })
            .filter_map(|(_, sample)| sample.percent)
            .reduce(u64::saturating_add)
    }

    fn active(&self, operation: Operation, second: u64) -> Option<u64> {
        let slot = tempo_activity_wire::physical_slot(operation)?;
        let source = match operation {
            Operation::Stockfish => {
                return [Source::TacticWorker, Source::GlyphWorker].into_iter()
                    .filter_map(|source| self.producers.get(&source))
                    .filter(|(seen, _)| second.saturating_sub(*seen) <= 8)
                    .map(|(_, producer)| producer.active[slot])
                    .reduce(u64::saturating_add);
            }
            Operation::DailyModel => Source::DailyQueue,
            _ => Source::Server,
        };
        let (seen, producer) = self.producers.get(&source)?;
        (second.saturating_sub(*seen) <= 8).then_some(producer.active[slot])
    }

    fn snapshot(&self, second: u64) -> Snapshot {
        let mut groups: BTreeMap<(Operation, i64), Vec<&Cohort>> = BTreeMap::new();
        for (&(operation, version, _), cohort) in &self.cohorts {
            groups.entry((operation, version)).or_default().push(cohort);
        }
        let progress = groups
            .into_iter()
            .map(|((operation, version), group)| {
                let first_active = group
                    .iter()
                    .filter(|item| item.value.state == ProgressState::Running)
                    .map(|item| item.first)
                    .min();
                let group: Vec<_> = group
                    .into_iter()
                    .filter(|item| {
                        first_active.is_none_or(|first| {
                            item.value.state != ProgressState::Done || item.seen >= first
                        })
                    })
                    .collect();
                let completed = group
                    .iter()
                    .fold(0u64, |sum, item| sum.saturating_add(item.value.completed));
                let total = group
                    .iter()
                    .try_fold(0u64, |sum, item| sum.checked_add(item.value.total?));
                let observed = group.iter().fold(0u64, |sum, item| {
                    sum.saturating_add(item.value.completed - item.baseline)
                });
                let active: Vec<_> = group
                    .iter()
                    .filter(|item| item.value.state == ProgressState::Running)
                    .collect();
                let last = active.iter().map(|item| item.advanced).max().unwrap_or(0);
                let first = group.iter().map(|item| item.first).min().unwrap_or(second);
                let any_stale = active
                    .iter()
                    .any(|item| second.saturating_sub(item.seen) > 90);
                let paused = if group.len() == 1 { group[0].paused } else { 0 };
                let elapsed = second.saturating_sub(first).saturating_sub(paused);
                let state = if !active.is_empty() {
                    if any_stale {
                        "stale"
                    } else if second.saturating_sub(last) > 90 {
                        "stalled"
                    } else {
                        "running"
                    }
                } else if group
                    .iter()
                    .any(|item| item.value.state == ProgressState::Paused)
                {
                    "paused"
                } else if group
                    .iter()
                    .any(|item| item.value.state == ProgressState::Failed)
                {
                    "failed"
                } else {
                    "done"
                };
                let incomplete_hold = group.iter().any(|item| {
                    matches!(
                        item.value.state,
                        ProgressState::Paused | ProgressState::Failed
                    )
                });
                let eta_seconds = total
                    .filter(|_| {
                        state == "running" && !incomplete_hold && observed >= 3 && elapsed > 0
                    })
                    .map(|total| {
                        elapsed
                            .saturating_mul(total.saturating_sub(completed))
                            .div_ceil(observed)
                    });
                Rollup {
                    descriptor: describe(operation),
                    version,
                    completed,
                    total,
                    eta_seconds,
                    state,
                    cohorts: group.len(),
                }
            })
            .collect();
        let mut recent = BTreeMap::new();
        for minute in self
            .history
            .iter()
            .rev()
            .take_while(|minute| minute.minute == second / 60)
        {
            recent.extend(
                minute
                    .operations
                    .iter()
                    .map(|(&operation, &totals)| (operation, totals)),
            );
        }
        for operation in [
            Operation::Stockfish,
            Operation::DailyModel,
            Operation::CoverageModel,
            Operation::OpeningModel,
        ] {
            if self
                .active(operation, second)
                .is_some_and(|active| active > 0)
            {
                recent.entry(operation).or_default();
            }
        }
        let services = recent
            .into_iter()
            .map(|(operation, recent)| Service {
                descriptor: describe(operation),
                recent,
                active: self.active(operation, second),
                child_cpu_percent: self.child_percent(operation, second),
            })
            .collect();
        let producers = self
            .producers
            .values()
            .map(|(seen, producer)| Producer {
                stale: second.saturating_sub(*seen) > 8,
                ..producer.clone()
            })
            .collect();
        Snapshot {
            second,
            truncated: second < self.truncated_until,
            progress,
            stockfish_backlog: self.stockfish_backlog
                .filter(|(seen, _)| second.saturating_sub(*seen) <= 8)
                .map(|(_, backlog)| backlog),
            services,
            history: self.history.iter().cloned().collect(),
            producers,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(cohort: i64, sequence: u64, completed: u64) -> Event {
        Event::Progress(Progress {
            operation: Operation::ForkScan,
            cohort,
            version: 1,
            scope: 10,
            sequence,
            completed,
            total: Some(10),
            state: ProgressState::Running,
        })
    }

    #[test]
    fn rollup_uses_committed_absolute_counts_and_wall_clock_throughput() {
        let mut state = State::default();
        state.accept(0, progress(1, 1, 2), false);
        state.accept(0, progress(2, 2, 0), false);
        assert!(state.snapshot(0).progress[0].eta_seconds.is_none());
        state.accept(6, progress(1, 3, 4), false);
        state.accept(6, progress(2, 4, 2), false);
        state.accept(6, progress(2, 4, 9), false);
        state.accept(6, progress(1, 2, 1), false);
        state.accept(6, progress(3, 5, 10), true);
        let snapshot = state.snapshot(6);
        assert_eq!(snapshot.progress.len(), 1);
        let group = &snapshot.progress[0];
        assert_eq!(
            (group.completed, group.total, group.eta_seconds),
            (6, Some(20), Some(21))
        );
        assert_eq!(state.snapshot(100).progress[0].state, "stale");
        assert!(state.snapshot(100).progress[0].eta_seconds.is_none());
    }

    #[test]
    fn silent_running_cohort_suppresses_eta_until_it_reports_again() {
        let mut state = State::default();
        state.accept(1, progress(1, 1, 0), false);
        state.accept(60, progress(2, 2, 0), false);
        state.accept(90, progress(2, 3, 3), false);

        let group = &state.snapshot(91).progress[0];
        assert_eq!(group.state, "running");
        assert!(group.eta_seconds.is_some());

        let group = &state.snapshot(92).progress[0];
        assert_eq!(group.state, "stale");
        assert_eq!(
            (group.completed, group.total, group.cohorts),
            (3, Some(20), 2)
        );
        assert_eq!(group.eta_seconds, None);

        state.accept(93, progress(1, 4, 1), false);
        let group = &state.snapshot(93).progress[0];
        assert_eq!(group.state, "running");
        assert_eq!(
            (group.completed, group.total, group.cohorts),
            (4, Some(20), 2)
        );
        assert!(group.eta_seconds.is_some());
    }

    #[test]
    fn unfinished_cohorts_stay_in_the_rollup_while_other_jobs_run() {
        let mut state = State::default();
        let Event::Progress(mut paused) = progress(1, 1, 4) else {
            unreachable!()
        };
        paused.state = ProgressState::Paused;
        state.accept(0, Event::Progress(paused), false);
        state.accept(5, progress(2, 2, 0), false);
        state.accept(10, progress(2, 3, 3), false);
        let group = &state.snapshot(10).progress[0];
        assert_eq!(
            (
                group.completed,
                group.total,
                group.cohorts,
                group.eta_seconds
            ),
            (7, Some(20), 2, None)
        );
    }

    #[test]
    fn completed_cohorts_cannot_block_new_progress_at_capacity() {
        let mut state = State::default();
        for i in 0..COHORTS as i64 {
            let Event::Progress(mut event) = progress(i, 1, 10) else {
                unreachable!()
            };
            event.state = ProgressState::Done;
            state.accept(0, Event::Progress(event), false);
        }
        state.accept(5, progress(COHORTS as i64, 1, 2), false);
        assert_eq!(state.snapshot(5).progress[0].completed, 2);
        assert_eq!(state.cohorts.len(), COHORTS);
        assert!(!state.snapshot(5).truncated);
    }

    #[test]
    fn concurrent_context_observations_never_lose_an_identity_change() {
        for different in [false, true] {
            let identity = Identity::default();
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|workers| {
                workers.spawn(|| {
                    barrier.wait();
                    identity.observe("first");
                });
                workers.spawn(|| {
                    barrier.wait();
                    identity.observe(if different { "other" } else { "first" });
                });
            });
            assert!(identity.dataset().is_some());
            assert_eq!(identity.changed.load(Ordering::Acquire), different);
        }
    }

    #[tokio::test]
    async fn mounted_activity_reads_only_its_optional_snapshot() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let database = temp.path().join("test.sqlite3");
        let connection = crate::Database::init(&database)?;
        let dataset = crate::db::dataset(&connection)?;
        connection.execute(
            "CREATE TABLE activity_write_probe (id INTEGER PRIMARY KEY)",
            [],
        )?;
        let mut lock_connection = rusqlite::Connection::open(&database)?;
        let view = Collector::start(&database).unwrap();
        let writer = crate::writer::Writer::start(connection, None)?;
        let runtime = Arc::new(crate::application::Runtime::new(
            database,
            writer.clone(),
            None,
        ));
        let Event::Progress(mut observation) = progress(1, 1, 4) else {
            unreachable!()
        };
        observation.operation = Operation::SkewerScan;
        tempo_activity_wire::emit(Event::EngineBacklog(EngineBacklog { searches: 31, ..EngineBacklog::default() }));
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = server.local_addr()?;
        let app =
            crate::router(temp.path(), address.port(), runtime).layer(Extension(view.view.clone()));
        let worker = tokio::spawn(async move { axum::serve(server, app).await });
        let client = reqwest::Client::new();
        let result = async {
            let valid = format!("http://{address}/api/activity?dataset={dataset}");
            assert_eq!(
                client.get(&valid).send().await?.status(),
                StatusCode::PRECONDITION_REQUIRED
            );
            let context: serde_json::Value = client
                .get(format!("http://{address}/api/context"))
                .send()
                .await?
                .json()
                .await?;
            assert_eq!(context["dataset"], dataset);
            let response = client
                .get(format!("http://{address}/api/activity?dataset=other"))
                .send()
                .await?;
            assert_eq!(response.status(), StatusCode::CONFLICT);

            let write = |db: &mut rusqlite::Connection| {
                crate::writer::bounded_transaction(
                    db,
                    Instant::now() + Duration::from_secs(2),
                    |tx| {
                        tx.execute("INSERT INTO activity_write_probe VALUES (1)", [])?;
                        Ok(())
                    },
                )
            };
            let lock = lock_connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let error = writer.foreground(write).await.unwrap_err();
            let sqlite = error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error)
                .expect("the original SQLite lock error must reach the caller");
            assert_eq!(sqlite.code, rusqlite::ErrorCode::DatabaseBusy);
            let count = |db: &rusqlite::Connection| {
                db.query_row("SELECT COUNT(*) FROM activity_write_probe", [], |row| {
                    row.get::<_, i64>(0)
                })
            };
            assert_eq!(count(&lock)?, 0);
            lock.rollback()?;
            writer.foreground(write).await?;
            assert_eq!(count(&lock_connection)?, 1);

            let (scan_jobs, scan_games) = writer.foreground(|db| {
                let start = || crate::job_store::NewJob::Command(crate::job_store::StartJob {
                    provider: "archive".into(),
                    operation: "scan".into(),
                });
                let job = crate::job_store::start(db, start(), &crate::job_store::Admission::Enabled)?;
                assert_eq!(crate::job_store::start(db, start(), &crate::job_store::Admission::Enabled)?, job);
                assert_eq!(crate::job_store::next(db, None, true)?.expect("archive scan").id, job);
                db.execute_batch(
                    "CREATE TEMP TRIGGER refuse_scan_checkpoint
                     BEFORE UPDATE OF archive_scan_plan ON main.jobs
                     BEGIN SELECT RAISE(ABORT,'scan checkpoint rejected'); END;",
                )?;
                assert!(crate::game_pipeline::start_scan(db, job, "fixture").is_err());
                db.execute_batch("DROP TRIGGER refuse_scan_checkpoint")?;
                crate::game_pipeline::start_scan(db, job, "fixture")?;
                assert!(crate::game_pipeline::start_scan(db, job, "fixture").is_err());
                let children: u64 = db.query_row(
                    "SELECT count(*) FROM jobs WHERE parent_id=?1", [job], |row| row.get(0),
                )?;
                assert!(children > 1);

                let feeder = crate::job_store::next(db, None, true)?.expect("archive feeder");
                assert_eq!(feeder.operation, "compare_all");
                crate::job_store::complete(db, feeder.id, "archive", "", None)?;
                let detector = crate::job_store::next(db, None, true)?.expect("archive detector");
                assert!(detector.operation != "compare_all");
                let tx = db.transaction()?;
                crate::job_store::fail_turn(&tx, &crate::job_store::FailedTurn {
                    job_id: detector.id,
                    message: "detector interrupted".into(),
                })?;
                tx.commit()?;
                crate::job_store::retry(db, job)?;
                assert!(crate::job_store::retry(db, job).is_err());

                db.execute(
                    "INSERT INTO jobs(provider,username,operation,status) VALUES ('pgn','Learner','upload','running')",
                    [],
                )?;
                let upload = db.last_insert_rowid();
                let game = |moves| {
                    let text = format!(
                        "[White \"Learner\"]\n[Date \"2026.12.01\"]\n[Black \"Other\"]\n[Result \"1-0\"]\n\n1. {moves} 1-0"
                    );
                    crate::games::archive_game(crate::chess::parse_pgn(&text, false, 1)?.remove(0)?, "Learner")
                };
                let first = game("e4 e5")?;
                let second = game("d4 d5")?;
                crate::game_pipeline::archive_upload(db, &first, upload, 41)?;
                let (lane, lanes): (i64, u64) = db.query_row(
                    "SELECT min(id),count(*) FROM jobs WHERE parent_id=?1",
                    [upload],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert!(lanes > 1);
                let tx = db.transaction()?;
                crate::job_store::complete_scan_game(&tx, lane, &first.game.id, false)?;
                crate::job_store::complete_in(&tx, lane, "archive", "", None)?;
                tx.commit()?;

                db.execute("UPDATE jobs SET status='running' WHERE id=?1", [upload])?;
                crate::game_pipeline::archive_upload(db, &second, upload, 85)?;
                let reopened: bool = db.query_row(
                    "SELECT status='queued' AND EXISTS(
                         SELECT 1 FROM job_games WHERE job_id=jobs.id AND game_id=?2 AND scanned=0
                     ) FROM jobs WHERE id=?1",
                    rusqlite::params![lane, second.game.id],
                    |row| row.get(0),
                )?;
                assert!(reopened);
                db.execute("UPDATE jobs SET status='running' WHERE id=?1", [upload])?;
                crate::game_pipeline::archive_upload(db, &second, upload, 85)?;

                // Archive expansion and retry, then fresh import lanes and one reopened lane.
                Ok((children + 2 + lanes + 1, 2 * lanes))
            }).await?;
            // A busy mounted Maia request reports the shared admission site,
            // even when this HTTP route bypasses Spar's convenience entry.
            let held = crate::opening_maia::test_hold().await;
            let admission: serde_json::Value = client
                .post(format!("http://{address}/api/openings/maia"))
                .json(&crate::chess::Route {
                    fen: crate::chess::fen(&crate::chess::position("")?),
                    moves: vec![],
                })
                .send().await?.error_for_status()?.json().await?;
            drop(held);
            assert_eq!(admission["kind"], "busy");

            // The progress marker follows the committed writer emissions on
            // the same observation stream so a partially drained snapshot
            // cannot be mistaken for an incorrect admission count.
            tempo_activity_wire::emit(Event::Progress(observation));

            let seen = tokio::time::timeout(Duration::from_secs(12), async {
                loop {
                    let response = client.get(&valid).send().await?;
                    if response.status() == StatusCode::SERVICE_UNAVAILABLE {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    }
                    assert_eq!(response.status(), StatusCode::OK);
                    let body: serde_json::Value = response.json().await?;
                    let writer_busy = body["services"].as_array().is_some_and(|items| {
                        items.iter().any(|item| {
                            item["name"] == "Writer outcomes"
                                && item["busy"].as_u64().is_some_and(|busy| busy > 0)
                                && item["last_sqlite_code"] == sqlite.extended_code
                        })
                    });
                    let enqueued = |operation: &str| body["history"].as_array().into_iter().flatten()
                        .filter_map(|minute| minute["enqueued"][operation].as_u64())
                        .sum::<u64>();
                    let reported_scan_jobs = enqueued("scan_job_admission");
                    let reported_scan_games = enqueued("scan_game_admission");
                    if writer_busy
                        && body["stockfish_backlog"]["searches"] == 31
                        && let Some(item) = body["progress"].as_array().and_then(|items| {
                            items.iter().find(|item| {
                                item["name"] == "Skewer detection" && item["completed"] == 4
                            })
                        })
                    {
                        let admission = body["services"].as_array().unwrap().iter()
                            .find(|row| row["name"] == "Opening model admission")
                            .expect("missing Maia admission observation");
                        assert_eq!(admission["category"], "Model Analysis");
                        assert_eq!(admission["file"], "src/opening_maia.rs");
                        assert_eq!(admission["symbol"], "opening_maia::read_before_deadline");
                        assert!(admission["busy"].as_u64().is_some_and(|busy| busy > 0));
                        assert_eq!(reported_scan_jobs, scan_jobs);
                        assert_eq!(reported_scan_games, scan_games);
                        return Ok::<_, anyhow::Error>(item.clone());
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await??;
            assert_eq!(seen["name"], "Skewer detection");
            Ok(())
        }
        .await;
        worker.abort();
        writer.close();
        result
    }
}
