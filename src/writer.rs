use anyhow::{Result, ensure};
use rusqlite::{Connection, Transaction, TransactionBehavior, hooks::Action};
use std::{
    collections::VecDeque,
    fs::File,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
use tempo_activity_wire::{Event, Operation, Outcome, Timing, emit, millis};
use tokio::sync::{oneshot, watch};

const WAITING: usize = 8;
const STUDY_RESERVED: usize = 2;
const REQUIRED_RESERVED: usize = 1;
const GENERAL_WAITING: usize = WAITING - STUDY_RESERVED - REQUIRED_RESERVED;
const WAIT_LIMIT: Duration = Duration::from_secs(2);
const FOREGROUND_TURNS: usize = 4;
pub(crate) const OPTIONAL_APPLY_BUDGET: Duration = Duration::from_millis(25);
const ARCHIVE_ADMISSION_WAIT: Duration = Duration::from_millis(15);
const ARCHIVE_APPLY_BUDGET: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub struct Unavailable;

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tempo's writer is busy. Retry the same operation.")
    }
}
impl std::error::Error for Unavailable {}

#[derive(Debug)]
pub(crate) struct BeforeCommitRollback;

impl std::fmt::Display for BeforeCommitRollback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The transaction rolled back. No changes were saved.")
    }
}

impl std::error::Error for BeforeCommitRollback {}

// Qualification applies use the service writer without its ordinary SQLite lock wait.
pub(crate) fn bounded_transaction<T>(
    db: &mut Connection,
    deadline: Instant,
    apply: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    ensure!(Instant::now() < deadline, Unavailable);
    let wait: u64 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    db.busy_timeout(Duration::ZERO)?;
    let result = (|| {
        ensure!(Instant::now() < deadline, Unavailable);
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.progress_handler(100, Some(move || Instant::now() >= deadline));
        let outcome = apply(&tx);
        // Leave rollback and a started commit free to complete.
        tx.progress_handler(0, None::<fn() -> bool>);
        let outcome = if Instant::now() >= deadline {
            Err(Unavailable.into())
        } else {
            outcome
        };
        match outcome {
            Ok(outcome) => {
                commit_observed(tx)?;
                Ok(outcome)
            }
            Err(error) => {
                if !tx.is_autocommit() {
                    tx.rollback()?;
                }
                Err(error.context(BeforeCommitRollback))
            }
        }
    })();
    db.busy_timeout(Duration::from_millis(wait))?;
    result
}

fn commit_observed(tx: Transaction<'_>) -> Result<()> {
    let started = Instant::now();
    let committed = tx.commit();
    observe_sqlite_outcome(
        Operation::DatabaseCommit,
        started.elapsed(),
        committed.is_ok(),
        committed.as_ref().err().and_then(rusqlite::Error::sqlite_error),
    );
    committed?;
    Ok(())
}

#[derive(Clone, Copy)]
enum OptionalTurn {
    Projection,
    Archive,
}

impl OptionalTurn {
    fn limits(self) -> (Duration, Duration) {
        match self {
            Self::Projection => (WAIT_LIMIT, OPTIONAL_APPLY_BUDGET),
            Self::Archive => (ARCHIVE_ADMISSION_WAIT, ARCHIVE_APPLY_BUDGET),
        }
    }
}

// The physical writer owns the connection's progress and commit hooks. Forecast
// callbacks decide whether stale work rolls back. All optional callers share
// this guard, including BEGIN, COMMIT and the wait for SQLite's write lock.
fn optional_turn<T>(
    db: &mut Connection,
    deadline: Instant,
    stopping: watch::Receiver<bool>,
    cancel: Option<watch::Receiver<bool>>,
    caller: Option<watch::Receiver<()>>,
    apply: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    let expired = move || Instant::now() >= deadline || *stopping.borrow()
        || cancel.as_ref().is_some_and(|stop| *stop.borrow())
        || caller.as_ref().is_some_and(|owner| owner.has_changed().is_err());
    ensure!(!expired(), Unavailable);
    let wait: u64 = db.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    db.busy_timeout(Duration::ZERO)?;
    db.progress_handler(100, Some(expired.clone()));
    db.commit_hook(Some(expired.clone()));
    let result = if expired() { Err(Unavailable.into()) } else { apply(db) };
    db.commit_hook(None::<fn() -> bool>);
    db.progress_handler(0, None::<fn() -> bool>);
    db.busy_timeout(Duration::from_millis(wait))?;
    // A successful commit is authoritative, even if delivery runs late.
    if let Err(error) = &result
        && let Some(sql) = error.downcast_ref::<rusqlite::Error>()
        && (matches!(sql.sqlite_error_code(), Some(
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
        )) || sql.sqlite_error().is_some_and(|e| e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_COMMITHOOK)
            || (expired() && sql.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted)))
    {
        return Err(Unavailable.into());
    }
    result
}

fn apply_optional<T>(
    db: &mut Connection,
    apply: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match apply(&tx) {
        Ok(result) => {
            commit_observed(tx)?;
            Ok(result)
        }
        Err(error) => {
            // An interrupted statement may already have rolled the transaction back.
            if !tx.is_autocommit() {
                tx.rollback()?;
            }
            Err(error)
        }
    }
}

fn observe_sqlite_outcome(
    operation: Operation,
    elapsed: Duration,
    succeeded: bool,
    sqlite_error: Option<&rusqlite::ffi::Error>,
) {
    let outcome = match sqlite_error.map(|error| error.code) {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => Outcome::Busy,
        _ if succeeded => Outcome::Ok,
        _ => Outcome::Failed,
    };
    emit(Event::Timing(Timing {
        operation,
        outcome,
        wait_ms: 0,
        run_ms: millis(elapsed),
        dispatch_ms: 0,
        open_ms: 0,
        encode_ms: 0,
        steps: 0,
        sqlite_code: sqlite_error.map_or(0, |error| error.extended_code),
    }));
}

type Apply =
    Box<dyn FnOnce(&mut Connection, Option<Instant>, &watch::Receiver<bool>) -> Option<String> + Send>;

fn deliver<T>(
    send: oneshot::Sender<Result<T>>,
    outcome: Result<T>,
    stopping: &watch::Receiver<bool>,
) -> Option<String> {
    // This runs on the physical writer even if the requester already dropped
    // its receiver. Domain rejections and cooperative interrupts are ordinary.
    let failure = if *stopping.borrow() {
        outcome.as_ref().err().and_then(|error| {
            let code = error
                .downcast_ref::<rusqlite::Error>()?
                .sqlite_error_code()?;
            (code != rusqlite::ErrorCode::OperationInterrupted).then(|| format!("{error:#}"))
        })
    } else {
        None
    };
    let sqlite_error = outcome.as_ref().err().and_then(|error| {
        error.chain().find_map(|cause| {
            cause.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error)
        })
    });
    observe_sqlite_outcome(
        Operation::DatabaseWriteOutcome,
        Duration::ZERO,
        outcome.is_ok(),
        sqlite_error,
    );
    let _ = send.send(outcome);
    failure
}

const WAITING_FOR_CLAIM: u8 = 0;
const CLAIMED: u8 = 1;
const EXPIRED: u8 = 2;

pub struct Admission<T> {
    deadline: Instant,
    claim: Arc<AtomicU8>,
    reply: oneshot::Receiver<Result<T>>,
}

impl<T> Admission<T> {
    pub async fn wait(mut self) -> Result<T> {
        match tokio::time::timeout_at(self.deadline.into(), &mut self.reply).await {
            Ok(reply) => reply?,
            Err(_)
                if self
                    .claim
                    .compare_exchange(
                        WAITING_FOR_CLAIM,
                        EXPIRED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok() =>
            {
                Err(Unavailable.into())
            }
            Err(_) => self.reply.await?,
        }
    }

    async fn wait_until_shutdown(self, mut shutdown: watch::Receiver<bool>) -> Result<T> {
        let claim = self.claim.clone();
        let mut reply = std::pin::pin!(self.wait());
        tokio::select! {
            result = &mut reply => result,
            _ = async {
                if shutdown.wait_for(|stopping| *stopping).await.is_err() {
                    std::future::pending::<()>().await;
                }
            } => {
                if claim.compare_exchange(
                    WAITING_FOR_CLAIM, EXPIRED, Ordering::AcqRel, Ordering::Acquire
                ).is_ok() {
                    Err(Unavailable.into())
                } else {
                    reply.await
                }
            }
        }
    }
}

struct Proposal {
    enqueued: Instant,
    deadline: Instant,
    claim: Arc<AtomicU8>,
    shutdown: Option<watch::Receiver<bool>>,
    apply: Apply,
}
#[derive(Clone, Copy)]
enum Lane {
    Study,
    Foreground,
    Required,
    Background,
}

#[derive(Default)]
struct Waiting {
    study: VecDeque<Proposal>,
    required: VecDeque<Proposal>,
    foreground: VecDeque<Proposal>,
    background: VecDeque<Proposal>,
    foreground_turns: usize,
    study_turns: usize,
    last_general_was_background: bool,
    closed: bool,
    optional: Option<Proposal>,
}
type Mailbox = (Mutex<Waiting>, Condvar);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriterExit {
    Returned,
    Panicked,
}

struct WriterCompletion(watch::Sender<Option<WriterExit>>);

impl Drop for WriterCompletion {
    fn drop(&mut self) {
        let exit = if std::thread::panicking() {
            WriterExit::Panicked
        } else {
            WriterExit::Returned
        };
        self.0.send_replace(Some(exit));
    }
}

type PreparationChange = fn(Action, &str, &str) -> bool;

#[derive(Default)]
struct PreparationWake {
    thread: Mutex<Option<std::thread::Thread>>,
    matches: OnceLock<PreparationChange>,
    change_pending: AtomicBool,
}

impl PreparationWake {
    fn unpark(&self) {
        if let Some(thread) = self.thread.lock().unwrap().as_ref() {
            thread.unpark();
        }
    }

    fn changed(&self) {
        if !self.change_pending.swap(true, Ordering::Release) {
            self.unpark();
        }
    }
}

struct Clients {
    mailbox: Arc<Mailbox>,
    stopping: watch::Receiver<bool>,
    completion: watch::Receiver<Option<WriterExit>>,
    study_preparation: Arc<PreparationWake>,
}

impl Clients {
    fn close(&self) {
        let (lock, ready) = &*self.mailbox;
        lock.lock().unwrap().closed = true;
        ready.notify_one();
    }
}

impl Drop for Clients {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Clone)]
pub struct Writer(Arc<Clients>);

impl Writer {
    #[cfg(test)]
    pub(crate) fn queued_background(&self) -> usize {
        let state = self.0.mailbox.0.lock().unwrap();
        state.required.len() + state.background.len()
    }

    #[cfg(test)]
    pub(crate) fn queued_foreground(&self) -> usize {
        let state = self.0.mailbox.0.lock().unwrap();
        state.study.len() + state.foreground.len()
    }

    #[cfg(test)]
    pub(crate) fn queued_study(&self) -> usize {
        self.0.mailbox.0.lock().unwrap().study.len()
    }

    #[cfg(test)]
    pub(crate) fn queued_optional(&self) -> bool {
        self.0.mailbox.0.lock().unwrap().optional.is_some()
    }

    #[cfg(test)]
    pub fn start(db: Connection, ownership: Option<File>) -> Result<Self> {
        let (_stop, shutdown) = watch::channel(false);
        Ok(Self::start_joinable(db, ownership, shutdown)?.0)
    }

    pub fn start_joinable(
        db: Connection,
        ownership: Option<File>,
        stopping: watch::Receiver<bool>,
    ) -> Result<(Self, std::thread::JoinHandle<Result<()>>)> {
        let mailbox = Arc::new((Mutex::new(Waiting::default()), Condvar::new()));
        let worker = mailbox.clone();
        let client_stopping = stopping.clone();
        let (completed, completion) = watch::channel(None);
        let preparation = Arc::new(PreparationWake::default());
        let wake = preparation.clone();
        let thread = std::thread::Builder::new()
            .name("tempo-writer".into())
            .spawn(move || {
                let _completed = WriterCompletion(completed);
                let _ownership = ownership;
                let mut db = db;
                let (lock, ready) = &*worker;
                let mut shutdown_failure = None;
                let mut observing_preparation = false;
                let preparation_write = Arc::new(AtomicBool::new(false));
                loop {
                    let proposal = {
                        let mut state = ready
                            .wait_while(lock.lock().unwrap(), |state| {
                                !state.closed
                                    && state.study.is_empty()
                                    && state.foreground.is_empty()
                                    && state.required.is_empty()
                                    && state.background.is_empty()
                                    && state.optional.is_none()
                            })
                            .unwrap();
                        let foreground = !state.foreground.is_empty();
                        let background = !state.required.is_empty() || !state.background.is_empty();
                        let study_ready = !state.study.is_empty();
                        let study_yields = study_ready
                            && state.study_turns == FOREGROUND_TURNS
                            && (foreground || background);
                        // Alternate the shared turns under sustained Study. Required
                        // and ordinary background proposals retain their common FIFO.
                        let prefer_background = if study_yields {
                            !state.last_general_was_background
                        } else {
                            state.foreground_turns >= FOREGROUND_TURNS
                        };
                        if study_ready && !study_yields {
                            state.study_turns = (state.study_turns + 1).min(FOREGROUND_TURNS);
                            state.foreground_turns =
                                (state.foreground_turns + 1).min(FOREGROUND_TURNS);
                            state.study.pop_front().unwrap()
                        } else if background && (!foreground || prefer_background) {
                            state.study_turns = 0;
                            state.foreground_turns = 0;
                            state.last_general_was_background = true;
                            // Keep one slot for required preparation, while preserving FIFO
                            // among already admitted background operations.
                            let required_first = match (state.required.front(), state.background.front()) {
                                (Some(required), Some(background)) => required.enqueued <= background.enqueued,
                                (Some(_), None) => true,
                                _ => false,
                            };
                            if required_first {
                                state.required.pop_front().unwrap()
                            } else {
                                state.background.pop_front().unwrap()
                            }
                        } else if foreground {
                            state.study_turns = 0;
                            state.last_general_was_background = false;
                            state.foreground_turns =
                                (state.foreground_turns + 1).min(FOREGROUND_TURNS);
                            state.foreground.pop_front().unwrap()
                        } else if let Some(forecast) = state.optional.take() {
                            state.study_turns = 0;
                            forecast
                        } else {
                            break;
                        }
                    };
                    // Do not let shutdown complete between observing the
                    // running state and claiming its last possible write.
                    let shutdown = proposal.shutdown.as_ref().map(watch::Receiver::borrow);
                    let started = Instant::now();
                    let claimed = started < proposal.deadline
                        && !shutdown.as_ref().is_some_and(|stopping| **stopping)
                        && proposal
                            .claim
                            .compare_exchange(
                                WAITING_FOR_CLAIM,
                                CLAIMED,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok();
                    drop(shutdown);
                    let wait_ms = tempo_activity_wire::millis(started.saturating_duration_since(proposal.enqueued));
                    let failure = (proposal.apply)(&mut db, claimed.then_some(started), &stopping);
                    emit(Event::Timing(Timing {
                        operation: Operation::DatabaseWrite,
                        outcome: if !claimed { Outcome::Timeout } else { Outcome::Handled },
                        wait_ms, run_ms: millis(started.elapsed()), dispatch_ms: 0, open_ms: 0,
                        encode_ms: 0, steps: 0, sqlite_code: 0,
                    }));
                    if !observing_preparation && let Some(&matches) = wake.matches.get() {
                        let touched = preparation_write.clone();
                        db.update_hook(Some(move |action, schema: &str, table: &str, _| {
                            if matches(action, schema, table) {
                                touched.store(true, Ordering::Relaxed);
                            }
                        }));
                        observing_preparation = true;
                        // The first read and installation may straddle this turn.
                        preparation_write.store(true, Ordering::Relaxed);
                    }
                    // Notify after SQLite leaves the transaction. The recipient
                    // checks its committed basis before acting on the hint.
                    if observing_preparation && db.is_autocommit()
                        && preparation_write.swap(false, Ordering::Relaxed)
                    {
                        wake.changed();
                    }
                    if shutdown_failure.is_none() {
                        shutdown_failure = failure;
                    }
                }
                match shutdown_failure {
                    Some(error) => {
                        anyhow::bail!("Claimed database write failed during shutdown: {error}")
                    }
                    None => Ok(()),
                }
            })?;
        Ok((
            Self(Arc::new(Clients {
                mailbox,
                stopping: client_stopping,
                completion,
                study_preparation: preparation,
            })),
            thread,
        ))
    }

    pub(crate) fn stopping(&self) -> watch::Receiver<bool> {
        self.0.stopping.clone()
    }

    pub(crate) fn completion(&self) -> watch::Receiver<Option<WriterExit>> {
        self.0.completion.clone()
    }

    /// Close delivery after producers stop. Already admitted proposals still
    /// resolve according to their ordinary claim deadline and cancellation.
    pub fn close(&self) {
        self.0.close();
    }

    pub fn submit<T: Send + 'static>(
        &self,
        background: bool,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<Admission<T>> {
        self.submit_before(background, Instant::now() + WAIT_LIMIT, None, apply)
    }

    pub async fn foreground<T: Send + 'static>(
        &self,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.submit(false, apply)?.wait().await
    }

    pub(crate) async fn foreground_until<T: Send + 'static>(
        &self,
        deadline: Instant,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let shutdown = self.stopping();
        self.submit_before(false, deadline, Some(shutdown.clone()), apply)?
            .wait_until_shutdown(shutdown)
            .await
    }

    pub(crate) fn submit_before<T: Send + 'static>(
        &self,
        background: bool,
        deadline: Instant,
        shutdown: Option<watch::Receiver<bool>>,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<Admission<T>> {
        let lane = if background { Lane::Background } else { Lane::Foreground };
        self.submit_in(lane, deadline, shutdown, apply)
    }

    pub(crate) async fn study<T: Send + 'static>(
        &self,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let shutdown = self.stopping();
        let preparation = self.0.study_preparation.clone();
        self.submit_in(
            Lane::Study,
            Instant::now() + WAIT_LIMIT,
            Some(shutdown.clone()),
            move |db| {
                let result = apply(db);
                preparation.unpark();
                result
            },
        )?.wait_until_shutdown(shutdown).await
    }

    pub(crate) fn register_study_preparation(&self, matches: PreparationChange) {
        *self.0.study_preparation.thread.lock().unwrap() = Some(std::thread::current());
        self.0.study_preparation.matches.get_or_init(|| matches);
    }

    pub(crate) fn take_preparation_change(&self) -> bool {
        self.0.study_preparation.change_pending.swap(false, Ordering::Acquire)
    }

    fn submit_in<T: Send + 'static>(
        &self,
        lane: Lane,
        deadline: Instant,
        shutdown: Option<watch::Receiver<bool>>,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<Admission<T>> {
        let (send, receive) = oneshot::channel();
        let (lock, ready) = &*self.0.mailbox;
        let mut state = lock.lock().unwrap();
        let running = shutdown.as_ref().map(watch::Receiver::borrow);
        ensure!(!state.closed, "Tempo writer has stopped");
        ensure!(!running.as_ref().is_some_and(|stop| **stop), Unavailable);
        let waiting = &mut *state;
        for queue in [&mut waiting.study, &mut waiting.required, &mut waiting.foreground, &mut waiting.background] {
            queue.retain(|proposal| proposal.claim.load(Ordering::Acquire) != EXPIRED);
        }
        let now = Instant::now();
        ensure!(now < deadline, Unavailable);
        let general = state.foreground.len() + state.background.len();
        let queue = match lane {
            Lane::Study => {
                ensure!(state.study.len() < STUDY_RESERVED, Unavailable);
                &mut state.study
            }
            Lane::Required => {
                ensure!(state.required.len() < REQUIRED_RESERVED, Unavailable);
                &mut state.required
            }
            Lane::Foreground => {
                ensure!(general < GENERAL_WAITING, Unavailable);
                &mut state.foreground
            }
            Lane::Background => {
                ensure!(general < GENERAL_WAITING, Unavailable);
                &mut state.background
            }
        };
        let claim = Arc::new(AtomicU8::new(WAITING_FOR_CLAIM));
        let proposal = Proposal {
            enqueued: now,
            deadline,
            claim: claim.clone(),
            shutdown: shutdown.clone(),
            apply: Box::new(move |db, timely, stop| {
                let result = if timely.is_some() {
                    apply(db)
                } else {
                    Err(Unavailable.into())
                };
                deliver(send, result, stop)
            }),
        };
        queue.push_back(proposal);
        ready.notify_one();
        drop(state);
        drop(running);
        emit(Event::Enqueued { operation: Operation::DatabaseWrite, units: 1 });
        Ok(Admission {
            deadline,
            claim,
            reply: receive,
        })
    }

    /// Optional projections share one pending proposal and run between ordinary turns.
    pub fn forecast<T: Send + 'static>(
        &self,
        deadline: Instant,
        shutdown: Option<&watch::Receiver<bool>>,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let admission = self.submit_optional(OptionalTurn::Projection, deadline, shutdown, None, apply)?;
        let runtime = tokio::runtime::Handle::current();
        match shutdown {
            Some(stop) => runtime.block_on(admission.wait_until_shutdown(stop.clone())),
            None => runtime.block_on(admission.wait()),
        }
    }

    /// Blocking projection workers supply their own shutdown signal in addition
    /// to the physical writer's. Both can veto an in-flight optional commit.
    pub(crate) fn publish_optional<T: Send + 'static>(
        &self,
        deadline: Instant,
        shutdown: &watch::Receiver<bool>,
        apply: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.forecast(deadline, Some(shutdown), move |db| apply_optional(db, apply))
    }

    /// Pace one addressed archive write behind both ordinary queues.
    pub(crate) fn archive_write<T: Send + 'static>(
        &self,
        deadline: Instant,
        apply: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let stop = self.stopping();
        let admission = self.submit_optional(OptionalTurn::Archive, deadline, Some(&stop), None, move |db| {
            apply_optional(db, apply)
        })?;
        tokio::runtime::Handle::current().block_on(admission.wait_until_shutdown(stop))
    }

    pub(crate) async fn optional_transaction<T: Send + 'static>(
        &self,
        deadline: Instant,
        apply: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.optional_transaction_for_caller(deadline, None, apply).await
    }

    // Only closure of the caller's lifetime channel cancels a disposable
    // publication. A claimed turn still resolves on the physical writer.
    pub(crate) async fn optional_transaction_for_caller<T: Send + 'static>(
        &self,
        deadline: Instant,
        caller: Option<watch::Receiver<()>>,
        apply: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let shutdown = self.stopping();
        let admission = self.submit_optional(
            OptionalTurn::Projection, deadline, Some(&shutdown), caller.clone(),
            move |db| apply_optional(db, apply),
        )?;
        let Some(mut owner) = caller else {
            return admission.wait_until_shutdown(shutdown).await;
        };
        let claim = admission.claim.clone();
        let mut reply = std::pin::pin!(admission.wait_until_shutdown(shutdown));
        tokio::select! {
            result = &mut reply => result,
            Err(_) = owner.changed() => {
                if claim.compare_exchange(
                    WAITING_FOR_CLAIM, EXPIRED, Ordering::AcqRel, Ordering::Acquire
                ).is_ok() {
                    Err(Unavailable.into())
                } else {
                    reply.await
                }
            }
        }
    }

    fn submit_optional<T: Send + 'static>(
        &self,
        turn: OptionalTurn,
        operation_deadline: Instant,
        shutdown: Option<&watch::Receiver<bool>>,
        caller: Option<watch::Receiver<()>>,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<Admission<T>> {
        let (wait, budget) = turn.limits();
        let deadline = operation_deadline.min(Instant::now() + wait);
        let cancel = shutdown.cloned();
        let claim = Arc::new(AtomicU8::new(WAITING_FOR_CLAIM));
        let (send, reply) = oneshot::channel();
        {
            let (lock, ready) = &*self.0.mailbox;
            let mut state = lock.lock().unwrap();
            let stopping = shutdown.map(watch::Receiver::borrow);
            ensure!(
                !state.closed
                    && Instant::now() < deadline
                    && !stopping.as_ref().is_some_and(|stopped| **stopped),
                Unavailable
            );
            ensure!(
                state
                    .optional
                    .as_ref()
                    .is_none_or(|proposal| proposal.claim.load(Ordering::Acquire) == EXPIRED),
                Unavailable
            );
            state.optional = Some(Proposal {
                enqueued: Instant::now(),
                deadline,
                claim: claim.clone(),
                shutdown: shutdown.cloned(),
                apply: Box::new(move |db, timely, stop| {
                    let result = if let Some(started) = timely {
                        optional_turn(db, operation_deadline.min(started + budget), stop.clone(), cancel, caller, apply)
                    } else {
                        Err(Unavailable.into())
                    };
                    deliver(send, result, stop)
                }),
            });
            ready.notify_one();
        }
        emit(Event::Enqueued { operation: Operation::DatabaseWrite, units: 1 });
        Ok(Admission { deadline, claim, reply })
    }

    /// The Games worker uses its own timer while waiting for admission.
    /// A claimed transaction resolves before the caller can retry.
    pub fn background_until<T: Send + 'static>(
        &self,
        deadline: Instant,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.background_before(deadline, Some(&self.0.stopping), apply)
    }

    /// A shutdown retires only unclaimed recovery work.
    pub fn recovery_until<T: Send + 'static>(
        &self,
        deadline: Instant,
        shutdown: &watch::Receiver<bool>,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.background_before(deadline, Some(shutdown), apply)
    }

    fn background_before<T: Send + 'static>(
        &self,
        deadline: Instant,
        shutdown: Option<&watch::Receiver<bool>>,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        tokio::runtime::Handle::current().block_on(self.background_before_async(Lane::Background, deadline, shutdown, apply))
    }

    pub(crate) async fn required_async<T: Send + 'static>(
        &self,
        deadline: Instant,
        shutdown: &watch::Receiver<bool>,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.background_before_async(Lane::Required, deadline, Some(shutdown), apply).await
    }

    async fn background_before_async<T: Send + 'static>(
        &self,
        lane: Lane,
        deadline: Instant,
        shutdown: Option<&watch::Receiver<bool>>,
        apply: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let apply = Arc::new(Mutex::new(Some(apply)));
        loop {
            let now = Instant::now();
            ensure!(
                now < deadline && !shutdown.is_some_and(|s| *s.borrow()),
                Unavailable
            );
            let work = apply.clone();
            let result = self.submit_in(
                lane,
                (now + WAIT_LIMIT).min(deadline),
                shutdown.cloned(),
                move |db| {
                    let apply = work.lock().unwrap().take().expect("writer claim is unique");
                    apply(db)
                },
            );
            let (outcome, claimed) = match result {
                Ok(admission) => {
                    let claim = admission.claim.clone();
                    let outcome = match shutdown {
                        Some(signal) => {
                            admission.wait_until_shutdown(signal.clone()).await
                        }
                        None => admission.wait().await,
                    };
                    (outcome, claim.load(Ordering::Acquire) == CLAIMED)
                }
                Err(error) => (Err(error), false),
            };
            match outcome {
                Err(error) if !claimed && error.is::<Unavailable>() => {
                    tokio::time::sleep(
                        deadline
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(50)),
                    ).await;
                }
                result => return result,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn optional_caller_disconnect_vetoes_commit_and_releases_writer() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE changes(id INTEGER PRIMARY KEY)")?;
        let writer = Writer::start(db, None)?;
        let (owner, caller) = watch::channel(());
        let result = writer.optional_transaction_for_caller(
            Instant::now() + WAIT_LIMIT, Some(caller), move |tx| {
                tx.execute("INSERT INTO changes VALUES(1)", [])?;
                drop(owner);
                Ok(())
            },
        ).await;
        assert!(result.unwrap_err().is::<Unavailable>());
        writer.study(|db| {
            assert!(db.is_autocommit());
            assert_eq!(db.execute("INSERT INTO changes VALUES(1)", [])?, 1);
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn optional_commit_rejects_late_changes_and_restores_writer() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.busy_timeout(Duration::from_millis(1234))?;
        db.execute_batch("CREATE TABLE changes(id INTEGER PRIMARY KEY)")?;
        let writer = Writer::start(db, None)?;
        let late = writer.optional_transaction(Instant::now() + WAIT_LIMIT, |tx| {
            assert_eq!(tx.pragma_query_value(None, "busy_timeout", |r| r.get::<_, u64>(0))?, 0);
            tx.execute("INSERT INTO changes VALUES(1)", [])?;
            std::thread::sleep(Duration::from_millis(35));
            Ok(())
        }).await;
        assert!(late.unwrap_err().is::<Unavailable>());
        writer.foreground(|db| {
            assert!(db.is_autocommit());
            assert_eq!(db.pragma_query_value(None, "busy_timeout", |r| r.get::<_, u64>(0))?, 1234);
            // Enough steps to catch a leaked progress handler, then a real commit.
            db.execute_batch("WITH RECURSIVE items(x) AS (VALUES(1) UNION ALL
                SELECT x+1 FROM items WHERE x<100) INSERT INTO changes SELECT x FROM items")?;
            Ok(())
        }).await?;
        writer.optional_transaction(Instant::now() + WAIT_LIMIT, |tx| {
            assert_eq!(tx.execute("DELETE FROM changes", [])?, 100);
            Ok(())
        }).await
    }

    #[tokio::test]
    async fn optional_sql_interrupt_releases_the_claim_for_study() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE changes(id INTEGER PRIMARY KEY)")?;
        let writer = Writer::start(db, None)?;
        let (claimed, entered) = oneshot::channel();
        let optional = tokio::spawn({
            let writer = writer.clone();
            async move {
                writer.optional_transaction(Instant::now() + WAIT_LIMIT, move |tx| {
                    tx.execute("INSERT INTO changes VALUES(1)", [])?;
                    claimed.send(()).unwrap();
                    let err = tx.query_row(
                        "WITH RECURSIVE items(x) AS (VALUES(1) UNION ALL
                         SELECT x+1 FROM items WHERE x<2000000) SELECT sum(x) FROM items",
                        [], |row| row.get::<_, i64>(0),
                    ).unwrap_err();
                    assert_eq!(err.sqlite_error_code(), Some(rusqlite::ErrorCode::OperationInterrupted));
                    Err::<(), _>(err.into())
                }).await
            }
        });
        entered.await?;
        writer.study(|db| {
            assert!(db.is_autocommit());
            assert_eq!(db.execute("INSERT INTO changes VALUES(1)", [])?, 1);
            Ok(())
        }).await?;
        assert!(optional.await?.unwrap_err().is::<Unavailable>());
        Ok(())
    }

    #[tokio::test]
    async fn optional_archive_honors_shorter_budget_and_shutdown() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE changes(id INTEGER PRIMARY KEY)")?;
        let (shutdown, stop) = watch::channel(false);
        let (writer, thread) = Writer::start_joinable(db, None, stop)?;
        tokio::task::spawn_blocking({
            let writer = writer.clone();
            move || {
                for cancel in [false, true] {
                    let shutdown = shutdown.clone();
                    let result = writer.archive_write(Instant::now() + WAIT_LIMIT, move |tx| {
                        tx.execute("INSERT INTO changes VALUES(1)", [])?;
                        if cancel {
                            shutdown.send_replace(true);
                        } else {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        Ok(())
                    });
                    assert!(result.unwrap_err().is::<Unavailable>());
                }
                Ok::<_, anyhow::Error>(())
            }
        }).await??;
        writer.foreground(|db| {
            assert_eq!(db.execute("INSERT INTO changes VALUES(1)", [])?, 1);
            Ok(())
        }).await?;
        writer.close();
        thread.join().unwrap()
    }

    #[tokio::test]
    async fn shutdown_reports_a_failed_claimed_commit_after_the_caller_drops_its_reply()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("writer.sqlite3");
        let db = Connection::open(&path)?;
        db.busy_timeout(Duration::from_millis(400))?;
        db.execute_batch("CREATE TABLE accepted (receipt TEXT PRIMARY KEY);")?;
        let mut reader = Connection::open(&path)?;
        let hold = reader.transaction()?;
        assert_eq!(
            hold.query_row("SELECT COUNT(*) FROM accepted", [], |r| r.get::<_, i64>(0))?,
            0
        );

        let (shutdown, stop) = watch::channel(false);
        let (writer, thread) = Writer::start_joinable(db, None, stop)?;
        let (claimed, entered) = oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let admission = writer.submit(false, move |db| {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute("INSERT INTO accepted VALUES ('exact receipt')", [])?;
            claimed.send(()).unwrap();
            gate.recv_timeout(WAIT_LIMIT)?;
            tx.commit()?;
            Ok(())
        })?;
        tokio::time::timeout(WAIT_LIMIT, entered).await??;
        shutdown.send_replace(true);
        drop(admission);
        release.send(())?;
        writer.close();
        let stopped =
            tokio::task::spawn_blocking(move || thread.join().expect("writer panicked")).await?;
        let error = stopped.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Claimed database write failed during shutdown"),
            "{error:#}"
        );
        hold.rollback()?;
        assert_eq!(
            reader.query_row("SELECT COUNT(*) FROM accepted", [], |r| r.get::<_, i64>(0))?,
            0
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_shutdown_retires_queued_work_and_waits_for_claimed_transactions() -> Result<()>
    {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE accepted (name TEXT PRIMARY KEY);")?;
        let writer = Writer::start(db, None)?;

        let (active, entered) = oneshot::channel();
        let (unblock, gate) = std::sync::mpsc::channel();
        let foreground = writer.submit(false, move |_| {
            active.send(()).unwrap();
            gate.recv()?;
            Ok(())
        })?;
        entered.await?;

        let (shutdown, signal) = watch::channel(false);
        let cancel_writer = writer.clone();
        let waiting = tokio::task::spawn_blocking(move || {
            cancel_writer.recovery_until(Instant::now() + WAIT_LIMIT, &signal, |db| {
                db.execute("INSERT INTO accepted VALUES ('cancelled')", [])?;
                Ok(())
            })
        });
        tokio::time::timeout(WAIT_LIMIT, async {
            let (mailbox, _) = &*writer.0.mailbox;
            while mailbox.lock().unwrap().background.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        shutdown.send_replace(true);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiting)
                .await??
                .unwrap_err()
                .is::<Unavailable>()
        );
        unblock.send(())?;
        foreground.wait().await?;

        let (shutdown, signal) = watch::channel(false);
        let (claimed, entered) = oneshot::channel();
        let (unblock, gate) = std::sync::mpsc::channel();
        let claim_writer = writer.clone();
        let mut recovery = tokio::task::spawn_blocking(move || {
            let submitted = Instant::now();
            let mut claimed = Some(claimed);
            claim_writer.recovery_until(submitted + WAIT_LIMIT, &signal, move |db| {
                claimed.take().unwrap().send(submitted.elapsed()).unwrap();
                gate.recv()?;
                let started = Instant::now();
                let tx = db.transaction()?;
                tx.execute("INSERT INTO accepted VALUES ('recovery')", [])?;
                tx.commit()?;
                Ok(started.elapsed())
            })
        });
        let recovery_wait = entered.await?;
        let submitted = Instant::now();
        let games = writer.submit(true, move |db| {
            let wait = submitted.elapsed();
            let started = Instant::now();
            let tx = db.transaction()?;
            tx.execute("INSERT INTO accepted VALUES ('games')", [])?;
            tx.commit()?;
            Ok((wait, started.elapsed()))
        })?;
        shutdown.send_replace(true);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut recovery)
                .await
                .is_err()
        );
        unblock.send(())?;
        let recovery_commit = recovery.await??;
        let (games_wait, games_commit) = games.wait().await?;
        assert!(games_wait >= Duration::from_millis(50));
        eprintln!(
            "Writer contention: recovery admission {recovery_wait:?}, commit {recovery_commit:?}; Games admission {games_wait:?}, commit {games_commit:?}"
        );
        let accepted = writer
            .submit(false, |db| {
                Ok(db.query_row(
                    "SELECT group_concat(name) FROM (SELECT name FROM accepted ORDER BY rowid)",
                    [],
                    |row| row.get::<_, String>(0),
                )?)
            })?
            .wait()
            .await?;
        assert_eq!(accepted, "recovery,games");
        Ok(())
    }

    #[tokio::test]
    async fn claimed_write_wait_does_not_hold_the_shutdown_watch() -> Result<()> {
        use std::{future::Future, task::Poll};

        let writer = Writer::start(Connection::open_in_memory()?, None)?;
        let (shutdown, signal) = watch::channel(false);
        let (claimed, entered) = oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let admission = writer.submit_before(
            true,
            Instant::now() + WAIT_LIMIT,
            Some(signal.clone()),
            move |_| {
                claimed.send(()).unwrap();
                gate.recv()?;
                Ok(())
            },
        )?;
        entered.await?;
        shutdown.send_replace(true);

        let mut waiting = std::pin::pin!(admission.wait_until_shutdown(signal));
        let still_waiting =
            std::future::poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx).is_pending())).await;

        let (published, notification) = oneshot::channel();
        let notify = std::thread::spawn(move || {
            shutdown.send_replace(true);
            let _ = published.send(());
        });
        let signalled = tokio::time::timeout(WAIT_LIMIT, notification).await;
        release.send(())?;
        waiting.await?;
        notify.join().unwrap();
        assert!(still_waiting, "Shutdown must wait for the claimed write");
        assert!(signalled.is_ok(), "Claimed write held the shutdown watch");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forecast_keeps_ordinary_capacity_and_waits_behind_both_ordinary_queues() -> Result<()>
    {
        let writer = Writer::start(Connection::open_in_memory()?, None)?;
        let (entered, started) = oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let hold = writer.submit(false, move |_| {
            entered.send(()).unwrap();
            gate.recv()?;
            Ok(())
        })?;
        started.await?;
        let optional_writer = writer.clone();
        let (event, mut order) = tokio::sync::mpsc::unbounded_channel();
        let forecast_event = event.clone();
        let optional = tokio::task::spawn_blocking(move || {
            optional_writer.forecast(Instant::now() + WAIT_LIMIT, None, move |_| {
                forecast_event.send("forecast")?;
                Ok(())
            })
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while writer.0.mailbox.0.lock().unwrap().optional.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        let mut ordinary = Vec::new();
        for index in 0..WAITING {
            let event = event.clone();
            let lane = match index {
                0..STUDY_RESERVED => Lane::Study,
                STUDY_RESERVED => Lane::Required,
                _ => Lane::Foreground,
            };
            ordinary.push(writer.submit_in(lane, Instant::now() + WAIT_LIMIT, None, move |_| {
                event.send(if matches!(lane, Lane::Required) {
                    "background"
                } else {
                    "foreground"
                })?;
                Ok(())
            })?);
        }
        release.send(())?;
        hold.wait().await?;
        for receipt in ordinary {
            receipt.wait().await?;
        }
        optional.await??;
        let observed = (0..=WAITING)
            .map(|_| order.try_recv())
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert_eq!(observed[3], "background");
        assert_eq!(observed[WAITING], "forecast");
        Ok(())
    }

    #[test]
    fn claimed_background_unavailable_is_not_retried() -> Result<()> {
        use std::sync::atomic::AtomicUsize;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_time()
            .build()?;
        let _entered = runtime.enter();
        let writer = Writer::start(Connection::open_in_memory()?, None)?;
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = attempts.clone();
        let result: Result<()> =
            writer.background_until(Instant::now() + Duration::from_secs(1), move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                Err(Unavailable.into())
            });
        assert!(result.unwrap_err().is::<Unavailable>());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn provider_deadline_expires_unclaimed_apply() -> Result<()> {
        let timer = tokio::runtime::Builder::new_multi_thread()
            .enable_time()
            .build()?;
        let _runtime = timer.enter();
        let writer = Writer::start(Connection::open_in_memory()?, None)?;
        let (entered, started) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let blocker = writer.submit(false, move |db| {
            db.execute_batch("CREATE TABLE records(id INTEGER)")?;
            entered.send(())?;
            gate.recv()?;
            Ok(())
        })?;
        started.recv()?;
        let expired = writer.background_until(Instant::now() + Duration::from_millis(40), |db| {
            db.execute("INSERT INTO records VALUES (1)", [])?;
            Ok(())
        });
        release.send(())?;
        blocker.reply.blocking_recv()??;
        assert!(expired.unwrap_err().is::<Unavailable>());
        writer.background_until(Instant::now() + Duration::from_secs(1), |db| {
            let count = db.query_row("SELECT count(*) FROM records", [], |row| {
                row.get::<_, usize>(0)
            })?;
            assert_eq!(0, count);
            Ok(())
        })
    }

    #[test]
    fn study_claims_first_and_general_lanes_resume_in_order() -> Result<()> {
        let writer = Writer::start(Connection::open_in_memory()?, None)?;
        let (opened, entered) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let in_flight = writer.submit(false, move |db| {
            db.execute("CREATE TABLE turns (tag TEXT)", [])?;
            opened.send(())?;
            gate.recv_timeout(WAIT_LIMIT)?;
            Ok(())
        })?;
        entered.recv_timeout(WAIT_LIMIT)?;

        fn record(tag: &'static str) -> impl FnOnce(&mut Connection) -> Result<()> + Send {
            move |db| {
                db.execute("INSERT INTO turns VALUES (?1)", [tag])?;
                Ok(())
            }
        }

        fn enqueue_study(writer: &Writer, tags: &'static [&'static str]) -> Result<Admission<()>> {
            let refill = writer.clone();
            writer.submit_in(Lane::Study, Instant::now() + WAIT_LIMIT, None, move |db| {
                let (tag, remaining) = tags.split_first().unwrap();
                record(tag)(db)?;
                if !remaining.is_empty() {
                    enqueue_study(&refill, remaining)?;
                }
                Ok(())
            })
        }

        let earlier = writer.submit(false, record("earlier foreground"))?;
        let study_first = enqueue_study(&writer, &[
            "study 1", "study 3", "study 4", "study 5", "study 6", "study 7", "study 8",
            "study 9", "study 10", "study 11", "study 12", "study 13", "study 14",
            "study 15", "study 16", "study 17",
        ])?;
        let study_second = writer.submit_in(
            Lane::Study, Instant::now() + WAIT_LIMIT, None, record("study 2"),
        )?;
        let later = writer.submit(false, record("later foreground"))?;
        let background = writer.submit(true, record("background"))?;
        let required = writer.submit_in(Lane::Required, Instant::now() + WAIT_LIMIT, None, record("required preparation"))?;

        release.send(())?;
        in_flight.reply.blocking_recv()??;
        earlier.reply.blocking_recv()??;
        study_first.reply.blocking_recv()??;
        study_second.reply.blocking_recv()??;
        later.reply.blocking_recv()??;
        background.reply.blocking_recv()??;
        required.reply.blocking_recv()??;
        let observed = writer.submit_in(Lane::Study, Instant::now() + WAIT_LIMIT, None, |db| {
            Ok(db.query_row(
                "SELECT group_concat(tag) FROM (SELECT tag FROM turns ORDER BY rowid)",
                [], |row| row.get::<_, String>(0),
            )?)
        })?.reply.blocking_recv()??;
        assert_eq!(observed, concat!(
            "study 1,study 2,study 3,study 4,background,",
            "study 5,study 6,study 7,study 8,earlier foreground,",
            "study 9,study 10,study 11,study 12,required preparation,",
            "study 13,study 14,study 15,study 16,later foreground,study 17",
        ));
        Ok(())
    }

    #[test]
    fn limits_waiting_work_and_reserves_a_background_turn() -> Result<()> {
        let writer = Writer::start(Connection::open_in_memory()?, None)?;
        let (opened, entered) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let in_flight = writer.submit(false, move |db| {
            db.execute("CREATE TABLE turns (tag TEXT)", [])?;
            opened.send(())?;
            gate.recv()?;
            Ok(())
        })?;
        entered.recv()?;
        let mut waiting = Vec::new();
        for _ in 0..GENERAL_WAITING - 1 {
            waiting.push(writer.submit(false, |db| {
                db.execute("INSERT INTO turns VALUES ('foreground')", [])?;
                Ok(())
            })?);
        }
        let background = writer.submit(true, |db| {
            Ok(db.query_row("SELECT count(*) FROM turns", [], |row| {
                row.get::<_, usize>(0)
            })?)
        })?;
        assert!(writer.submit(true, |_| Ok(())).is_err());
        assert!(writer.submit(false, |_| Ok(())).is_err());
        for lane in [Lane::Study, Lane::Study, Lane::Required] {
            waiting.push(writer.submit_in(lane, Instant::now() + WAIT_LIMIT, None, |db| {
                db.execute("INSERT INTO turns VALUES ('reserved')", [])?;
                Ok(())
            })?);
        }
        assert!(writer.submit_in(Lane::Study, Instant::now() + WAIT_LIMIT, None, |_| Ok(())).is_err());
        assert!(writer.submit_in(Lane::Required, Instant::now() + WAIT_LIMIT, None, |_| Ok(())).is_err());
        release.send(())?;
        in_flight.reply.blocking_recv()??;
        assert_eq!(background.reply.blocking_recv()??, 3);
        for turn in waiting {
            turn.reply.blocking_recv()??;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod report_tests {
    use super::*;

    // Signal cancellation from inside the addressed SQL statement, after
    // admission and BEGIN, before the transaction can authorize a commit.
    pub(crate) fn cancel_on_write(db: &Connection, target: &'static str) -> watch::Receiver<bool> {
        let (stop, shutdown) = watch::channel(false);
        db.update_hook(Some(move |_, _: &str, table: &str, _| {
            if table == target {
                stop.send_replace(true);
            }
        }));
        shutdown
    }

    #[tokio::test]
    async fn settings_rollback_reports_uncommitted_changes() -> Result<()> {
        use axum::response::IntoResponse;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.sqlite");
        let db = crate::db::Database::init(&path)?;
        let before = serde_json::to_value(crate::learning_store::settings(&db)?)?;
        let mut input = before.clone();
        input["retention_percent"] = serde_json::json!(90);
        assert_ne!(input, before);
        db.update_hook(Some(move |_, _: &str, table: &str, _| {
            if table == "learning_settings" {
                std::thread::sleep(crate::learning_store::LIVE_BUDGET + Duration::from_millis(10));
            }
        }));
        let writer = Writer::start(db, None)?;
        let save = crate::db::interactive::commands::save_learning_settings(writer);
        let error = save
            .execute(serde_json::from_value(input)?)
            .await
            .unwrap_err();
        let response = crate::http_result::ApiError(error).into_response();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let read = crate::db::Database::read(&path)?;
        assert_eq!(
            serde_json::to_value(crate::learning_store::settings(&read)?)?,
            before
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1024).await?;
        let body: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(body["code"], "writer_busy");
        assert_eq!(
            body["error"],
            "The transaction rolled back. No changes were saved."
        );
        Ok(())
    }
}
