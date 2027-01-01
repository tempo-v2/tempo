//! Preparation owns the physical permit. Accepted deliveries outlive the dispatch deadline.
use crate::{http_result::ApiError, writer};
use anyhow::Result;
use std::{sync::Arc, time::Instant};
use tokio::sync::Semaphore;

pub(crate) async fn prepare_before<T: Send + 'static>(
    slots: &Arc<Semaphore>,
    busy: fn() -> ApiError,
    deadline: Instant,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    work: impl FnOnce(Arc<dyn Fn() -> bool + Send + Sync>) -> Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    prepare_controlled_before(slots, busy, deadline, shutdown, move |stop, _| work(stop)).await
}

pub(crate) async fn prepare_controlled_before<T: Send + 'static>(
    slots: &Arc<Semaphore>,
    busy: fn() -> ApiError,
    deadline: Instant,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    work: impl FnOnce(Arc<dyn Fn() -> bool + Send + Sync>, &std::sync::atomic::AtomicBool) -> Result<T>
    + Send
    + 'static,
) -> Result<T, ApiError> {
    let permit = slots.clone().try_acquire_owned().map_err(|_| busy())?;
    prepare_reserved_before(permit, busy, deadline, shutdown, work).await.map(|(_, value)| value)
}

// A receive-to-release read can already own a physical worker. Move its
// permit into the blocking task, including when the HTTP waiter detaches.
pub(crate) async fn prepare_reserved_before<T: Send + 'static>(
    permit: tokio::sync::OwnedSemaphorePermit,
    busy: fn() -> ApiError,
    deadline: Instant,
    shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    work: impl FnOnce(Arc<dyn Fn() -> bool + Send + Sync>, &std::sync::atomic::AtomicBool) -> Result<T>
    + Send
    + 'static,
) -> Result<(tokio::sync::OwnedSemaphorePermit, T), ApiError> {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Cancel {
        flag: Arc<AtomicBool>,
        task: tokio::task::AbortHandle,
    }

    impl Drop for Cancel {
        fn drop(&mut self) {
            self.flag.store(true, Ordering::Relaxed);
            self.task.abort();
        }
    }

    let flag = Arc::new(AtomicBool::new(false));
    let worker_flag = flag.clone();
    let worker_shutdown = shutdown.clone();
    let task = tokio::task::spawn_blocking(move || {
        let cancellation = worker_flag.clone();
        let stopped = Arc::new(move || {
            cancellation.load(Ordering::Relaxed)
                || Instant::now() >= deadline
                || worker_shutdown
                    .as_ref()
                    .is_some_and(|signal| *signal.borrow())
        });
        if stopped() {
            return Err(busy());
        }
        let result = work(stopped.clone(), &worker_flag);
        if stopped() {
            return Err(busy());
        }
        result.map(|value| (permit, value)).map_err(ApiError)
    });
    let _cancel = Cancel {
        flag,
        task: task.abort_handle(),
    };
    tokio::select! {
        result = tokio::time::timeout_at(deadline.into(), task) => result
            .map_err(|_| busy())?
            .map_err(|error| ApiError(error.into()))?,
        () = async {
            if let Some(mut stop) = shutdown
                && stop.wait_for(|stopping| *stopping).await.is_ok()
            {
                return;
            }
            std::future::pending::<()>().await;
        } => Err(busy()),
    }
}

// Once a blocking delivery starts, its writer claims resolve through the
// original command. Only dispatch itself can be abandoned by this waiter.
pub(crate) async fn dispatch_before<T: Send + 'static>(
    deadline: Instant,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    let (start, started) = tokio::sync::oneshot::channel();
    let mut started = started;
    let task = tokio::task::spawn_blocking(move || {
        if start.send(()).is_err() || Instant::now() >= deadline {
            return Err(writer::Unavailable.into());
        }
        work()
    });
    if tokio::time::timeout_at(deadline.into(), &mut started)
        .await
        .is_err()
    {
        started.close();
        if started.try_recv().is_err() {
            task.abort();
            return Err(ApiError(writer::Unavailable.into()));
        }
    }
    task.await
        .map_err(|error| ApiError(error.into()))?
        .map_err(ApiError)
}
