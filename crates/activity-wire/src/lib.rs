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

pub const MESSAGE_BYTES: usize = 512;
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
    outcome: Outcome,
}

impl PhysicalWork {
    pub fn start(operation: Operation) -> Self {
        if let Some(index) = physical_slot(operation) {
            ACTIVE[index].fetch_add(1, Ordering::Relaxed);
        }
        Self {
            operation,
            started: Instant::now(),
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
        timing(self.operation, self.outcome, self.started.elapsed());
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum Event {
    Timing(Timing),
    Progress(Progress),
    Heartbeat {
        pid: u32,
        dropped: u64,
        source: Source,
        cpu_ms: Option<u64>,
        reaped_cpu_ms: Option<u64>,
        active: [u64; 4],
        children: [[u32; 2]; CHILD_SLOTS],
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Server,
    TacticWorker,
    DailyQueue,
}

pub fn millis(duration: Duration) -> u32 {
    duration.as_millis().min(u32::MAX as u128) as u32
}

pub fn timing(operation: Operation, outcome: Outcome, run: Duration) {
    emit(Event::Timing(Timing {
        operation,
        outcome,
        wait_ms: 0,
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
