//! Bounded, best-effort observations. No producer gets a collector handle.
use serde::{Deserialize, Serialize};
use std::{
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

pub const MESSAGE_BYTES: usize = 1024;
pub const CAPACITY: usize = 1024;
static SENDER: Mutex<Option<SyncSender<Event>>> = Mutex::new(None);
static DROPPED: AtomicU64 = AtomicU64::new(0);
const PHYSICAL: [Operation; 4] = [
    Operation::Stockfish,
    Operation::DailyModel,
    Operation::CoverageModel,
    Operation::OpeningModel,
];
static ACTIVE: [AtomicU64; PHYSICAL.len()] = [const { AtomicU64::new(0) }; PHYSICAL.len()];

const CHILD_SLOTS: usize = 8;
static CHILDREN: [AtomicU64; CHILD_SLOTS] = [const { AtomicU64::new(0) }; CHILD_SLOTS];

pub struct ChildObservation(usize);

impl Drop for ChildObservation {
    fn drop(&mut self) {
        CHILDREN[self.0].store(0, Ordering::Relaxed);
    }
}

pub fn observe_child(operation: Operation, pid: Option<u32>) -> Option<ChildObservation> {
    let pid = pid?;
    let operation = physical_slot(operation)? + 1;
    let encoded = (operation as u64) << 32 | u64::from(pid);
    let slot = CHILDREN.iter().position(|child| {
        child
            .compare_exchange(0, encoded, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    });
    if slot.is_none() {
        note_drop();
    }
    slot.map(ChildObservation)
}

pub fn physical_operation(index: u32) -> Option<Operation> {
    PHYSICAL.get(index.checked_sub(1)? as usize).copied()
}

pub fn physical_slot(operation: Operation) -> Option<usize> {
    PHYSICAL
        .iter()
        .position(|&candidate| candidate == operation)
}

pub struct PhysicalWork {
    operation: Operation,
    started: Instant,
    wait: Duration,
    outcome: Outcome,
}

impl PhysicalWork {
    pub fn start(operation: Operation) -> Self {
        Self::start_after(operation, Duration::ZERO)
    }

    pub fn start_after(operation: Operation, wait: Duration) -> Self {
        if let Some(index) = physical_slot(operation) {
            ACTIVE[index].fetch_add(1, Ordering::Relaxed);
        }
        Self {
            operation,
            started: Instant::now(),
            wait,
            outcome: Outcome::Failed,
        }
    }

    pub fn finish(mut self, outcome: Outcome) {
        self.outcome = outcome;
    }
}

impl Drop for PhysicalWork {
    fn drop(&mut self) {
        if let Some(index) = physical_slot(self.operation) {
            ACTIVE[index].fetch_sub(1, Ordering::Relaxed);
        }
        timing_with_wait(self.operation, self.outcome, self.wait, self.started.elapsed());
    }
}

pub fn note_drop() {
    DROPPED.fetch_add(1, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    MateScan,
    MaterialScan,
    ForkScan,
    CaptureScan,
    PinScan,
    SkewerScan,
    DiscoveryScan,
    OpeningScan,
    Stockfish,
    StockfishAdmission,
    StockfishCacheLookupDelivery,
    StockfishCacheWriteDelivery,
    StockfishCacheOpen,
    StockfishCacheLookup,
    StockfishCacheWrite,
    StockfishCacheRestart,
    ScanJobAdmission,
    ScanGameAdmission,
    QualificationFindingAdmission,
    QualificationSearchAdmission,
    DatabaseRead,
    DatabaseWrite,
    DatabaseWriteOutcome,
    DatabaseCommit,
    DailyModel,
    CoverageModel,
    OpeningModel,
    OpeningModelAdmission,
    OpeningPreparation,
    DailyPreparation,
    OpeningPatterns,
    NightlyGaps,
    BookRecovery,
    BookCueRefresh,
    OpeningReplyEdit,
    PayloadReclaim,
    GamesTurn,
    Http,
    StudyApi,
    StudyNext,
    StudyDecision,
    StudyAddition,
    StudyAdditionReceipt,
    GamesApi,
    TacticsApi,
    OpeningsApi,
    DrillApi,
    SettingsApi,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Handled,
    Failed,
    Busy,
    Timeout,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Timing {
    pub operation: Operation,
    pub outcome: Outcome,
    pub wait_ms: u32,
    pub run_ms: u32,
    pub dispatch_ms: u32,
    pub open_ms: u32,
    pub encode_ms: u32,
    pub steps: u32,
    pub sqlite_code: i32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressState {
    Running,
    Paused,
    Failed,
    Done,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct Progress {
    pub operation: Operation,
    pub cohort: i64,
    pub version: i64,
    pub scope: i64,
    pub sequence: u64,
    pub completed: u64,
    pub total: Option<u64>,
    pub state: ProgressState,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct EngineBacklog {
    pub searches: u64,
    #[serde(default)]
    pub unknown_findings: u64,
    pub estimated: bool,
    pub status_partial: bool,
    pub delayed: u64,
    pub paused: u64,
    pub retained: u64,
    pub retained_more: bool,
    pub more: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct EngineQueue {
    pub waiting: u64,
    pub running: u64,
    pub completed: u64,
    pub reused: u64,
    pub unsuccessful: u64,
    #[serde(default)]
    pub memory_hits: u64,
    #[serde(default)]
    pub disk_hits_by_age: [u64; 5],
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct StockfishCache {
    pub bytes: u64,
    pub evictions: u64,
    pub writes_paused: bool,
}

static STOCKFISH_CACHE: std::sync::Mutex<Option<StockfishCache>> = std::sync::Mutex::new(None);

pub fn publish_stockfish_cache(status: StockfishCache) {
    if let Ok(mut latest) = STOCKFISH_CACHE.try_lock() {
        *latest = Some(status);
    }
}

pub enum CacheHit {
    Memory,
    Disk { age: Option<Duration> },
}

fn disk_age_bucket(age: Option<Duration>) -> usize {
    match age.map(|age| age.as_secs()) {
        Some(0..3600) => 0,
        Some(3600..86400) => 1,
        Some(86400..604800) => 2,
        Some(604800..) => 3,
        None => 4,
    }
}

static ENGINE_QUEUE: std::sync::Mutex<EngineQueue> = std::sync::Mutex::new(EngineQueue {
    waiting: 0, running: 0, completed: 0, reused: 0, unsuccessful: 0,
    memory_hits: 0, disk_hits_by_age: [0; 5],
});

pub struct EngineAdmission {
    admitted: Instant,
    pending: u64,
    running: bool,
}

impl EngineAdmission {
    pub fn new(pending: u64) -> Self {
        ENGINE_QUEUE.lock().unwrap().waiting += pending;
        emit(Event::Enqueued { operation: Operation::Stockfish, units: pending });
        Self { admitted: Instant::now(), pending, running: false }
    }

    pub fn reused(&mut self, hit: CacheHit) {
        let mut counts = ENGINE_QUEUE.lock().unwrap();
        self.pending -= 1;
        counts.waiting -= 1;
        counts.reused += 1;
        match hit {
            CacheHit::Memory => counts.memory_hits += 1,
            CacheHit::Disk { age } => counts.disk_hits_by_age[disk_age_bucket(age)] += 1,
        }
    }

    pub fn start(&mut self) -> Duration {
        let mut counts = ENGINE_QUEUE.lock().unwrap();
        counts.waiting -= self.pending;
        counts.running += self.pending;
        self.running = true;
        self.admitted.elapsed()
    }

    pub fn finish(mut self, success: bool) {
        let mut counts = ENGINE_QUEUE.lock().unwrap();
        counts.running -= self.pending;
        if success {
            counts.completed += self.pending;
        } else {
            counts.unsuccessful += self.pending;
        }
        self.pending = 0;
    }
}

impl Drop for EngineAdmission {
    fn drop(&mut self) {
        if self.pending == 0 {
            return;
        }
        let mut counts = ENGINE_QUEUE.lock().unwrap();
        if self.running {
            counts.running -= self.pending;
        } else {
            counts.waiting -= self.pending;
        }
        counts.unsuccessful += self.pending;
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum Event {
    Timing(Timing),
    Enqueued { operation: Operation, units: u64 },
    EngineBacklog(EngineBacklog),
    Progress(Progress),
    Heartbeat {
        pid: u32,
        dropped: u64,
        source: Source,
        cpu_ms: Option<u64>,
        reaped_cpu_ms: Option<u64>,
        #[serde(default)]
        engine_queue: EngineQueue,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stockfish_cache: Option<StockfishCache>,
        active: [u64; 4],
        children: [[u32; 2]; CHILD_SLOTS],
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Server,
    TacticWorker,
    GlyphWorker,
    DailyQueue,
    StockfishCache,
}

pub fn millis(duration: Duration) -> u32 {
    duration.as_millis().min(u32::MAX as u128) as u32
}

pub fn timing(operation: Operation, outcome: Outcome, run: Duration) {
    timing_with_wait(operation, outcome, Duration::ZERO, run);
}

fn timing_with_wait(operation: Operation, outcome: Outcome, wait: Duration, run: Duration) {
    emit(Event::Timing(Timing {
        operation,
        outcome,
        wait_ms: millis(wait),
        run_ms: millis(run),
        dispatch_ms: 0,
        open_ms: 0,
        encode_ms: 0,
        steps: 0,
        sqlite_code: 0,
    }));
}

pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Counts produced by the durable queue owners. Publish only after the
/// enclosing transaction succeeds. Each nonzero count has its own unit.
#[derive(Default)]
pub struct QueueAdmissions {
    pub scan_jobs: u64,
    pub scan_games: u64,
    pub findings: u64,
    pub searches: u64,
}

impl QueueAdmissions {
    pub fn emit(self) {
        for (operation, units) in [
            (Operation::ScanJobAdmission, self.scan_jobs),
            (Operation::ScanGameAdmission, self.scan_games),
            (Operation::QualificationFindingAdmission, self.findings),
            (Operation::QualificationSearchAdmission, self.searches),
        ] {
            if units != 0 {
                emit(Event::Enqueued { operation, units });
            }
        }
    }
}

pub fn emit(event: Event) {
    match SENDER.try_lock() {
        Ok(sender) => {
            if let Some(sender) = sender.as_ref()
                && sender.try_send(event).is_err()
            {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
        Err(_) => {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[must_use]
pub struct Registration;

impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut sender) = SENDER.lock() {
            *sender = None;
        }
    }
}

pub fn register() -> Option<(Registration, Receiver<Event>)> {
    let mut sender = SENDER.lock().ok()?;
    if sender.is_some() {
        return None;
    }
    let (tx, rx) = sync_channel(CAPACITY);
    *sender = Some(tx);
    Some((Registration, rx))
}

pub fn heartbeat(source: Source) -> Event {
    Event::Heartbeat {
        pid: std::process::id(),
        dropped: dropped(),
        source,
        cpu_ms: cpu_time(libc::RUSAGE_SELF),
        reaped_cpu_ms: cpu_time(libc::RUSAGE_CHILDREN),
        engine_queue: *ENGINE_QUEUE.lock().unwrap(),
        stockfish_cache: (source == Source::StockfishCache)
            .then(|| *STOCKFISH_CACHE.lock().unwrap())
            .flatten(),
        active: std::array::from_fn(|index| ACTIVE[index].load(Ordering::Relaxed)),
        children: std::array::from_fn(|index| {
            let encoded = CHILDREN[index].load(Ordering::Relaxed);
            [(encoded >> 32) as u32, encoded as u32]
        }),
    }
}

fn cpu_time(who: libc::c_int) -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // getrusage initializes the supplied structure on success.
    let usage = unsafe {
        if libc::getrusage(who, usage.as_mut_ptr()) != 0 {
            return None;
        }
        usage.assume_init()
    };
    let millis = |time: libc::timeval| {
        (time.tv_sec as u64)
            .saturating_mul(1000)
            .saturating_add(time.tv_usec as u64 / 1000)
    };
    Some(millis(usage.ru_utime).saturating_add(millis(usage.ru_stime)))
}

pub fn socket_path(database: &Path) -> PathBuf {
    database.with_extension("tq").join("act")
}

pub fn forward(path: PathBuf, source: Source) -> Option<Registration> {
    let (registration, receiver) = register()?;
    thread::Builder::new()
        .name("tempo-activity-sender".into())
        .spawn(move || {
            let Ok(socket) = UnixDatagram::unbound() else {
                return;
            };
            if socket.set_nonblocking(true).is_err() {
                return;
            }
            let send = |event| {
                let sent = serde_json::to_vec(&event).ok().is_some_and(|bytes| {
                    bytes.len() <= MESSAGE_BYTES && socket.send_to(&bytes, &path).is_ok()
                });
                if !sent {
                    DROPPED.fetch_add(1, Ordering::Relaxed);
                }
            };
            let mut next_heartbeat = Instant::now();
            loop {
                if Instant::now() >= next_heartbeat {
                    send(heartbeat(source));
                    next_heartbeat = Instant::now() + Duration::from_secs(2);
                }
                match receiver.recv_timeout(Duration::from_millis(100)) {
                    Ok(event) => send(event),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        })
        .ok()?;
    Some(registration)
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn cache_age_boundaries_and_unknown_are_distinct() {
        let ages = [Some(3599), Some(3600), Some(86400), Some(604800), None];
        assert_eq!(
            ages.map(|age| disk_age_bucket(age.map(Duration::from_secs))),
            [0, 1, 2, 3, 4],
        );
    }

    #[test]
    fn largest_stockfish_cache_heartbeat_fits_the_wire_budget() {
        let event = Event::Heartbeat {
            pid: u32::MAX,
            dropped: u64::MAX,
            source: Source::StockfishCache,
            cpu_ms: Some(u64::MAX),
            reaped_cpu_ms: Some(u64::MAX),
            engine_queue: EngineQueue {
                waiting: u64::MAX,
                running: u64::MAX,
                completed: u64::MAX,
                reused: u64::MAX,
                unsuccessful: u64::MAX,
                memory_hits: u64::MAX,
                disk_hits_by_age: [u64::MAX; 5],
            },
            stockfish_cache: Some(StockfishCache {
                bytes: u64::MAX,
                evictions: u64::MAX,
                writes_paused: true,
            }),
            active: [u64::MAX; 4],
            children: [[u32::MAX; 2]; CHILD_SLOTS],
        };
        let frame = serde_json::to_vec(&event).unwrap();
        assert!(frame.len() <= MESSAGE_BYTES, "{}", frame.len());
    }
}
