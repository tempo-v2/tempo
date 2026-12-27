//! A single requested Maia distribution over a manually played route.
use anyhow::{Result, ensure};
use serde::Serialize;
use std::{collections::BTreeMap, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
    time::{Instant, timeout_at},
};

static SLOT: Semaphore = Semaphore::const_new(1);

pub(crate) async fn drain() {
    let _physical_worker = SLOT.acquire().await;
}
const MAX_REPLY: usize = 16 * 1024;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum View {
    Ready {
        probabilities: BTreeMap<String, f64>,
    },
    Terminal,
    Busy,
    Unavailable,
}

pub(crate) async fn read(route: crate::chess::Route) -> Result<View> {
    read_from(route, Instant::now()).await
}

pub(crate) async fn read_from(route: crate::chess::Route, start: Instant) -> Result<View> {
    let deadline = start + Duration::from_secs(8);
    if Instant::now() >= deadline { return Ok(View::Unavailable); }
    // Validation errors, terminal positions and busy admission all bypass
    // the worker. They still expire against the same request clock.
    let result = read_before_deadline(route, deadline).await;
    if Instant::now() >= deadline { return Ok(View::Unavailable); }
    result
}

async fn read_before_deadline(route: crate::chess::Route, deadline: Instant) -> Result<View> {
    let board = crate::chess::board_at(&route, route.moves.len())?;
    if Instant::now() >= deadline { return Ok(View::Unavailable); }
    let moves = crate::chess::legal(&board);
    if moves.is_empty() {
        return Ok(View::Terminal);
    }
    if Instant::now() >= deadline { return Ok(View::Unavailable); }
    let Ok(slot) = SLOT.try_acquire() else {
        tempo_activity_wire::timing(tempo_activity_wire::Operation::OpeningModelAdmission,
            tempo_activity_wire::Outcome::Busy, Duration::ZERO);
        return Ok(View::Busy);
    };
    // Keep the physical slot even if the browser or HTTP task disconnects.
    let run = tokio::spawn(async move {
        let _slot = slot;
        evaluate(route, &moves, deadline, Command::spawn)
            .await
            .unwrap_or(View::Unavailable)
    });
    deliver(run, deadline).await
}

async fn deliver(run: tokio::task::JoinHandle<View>, deadline: Instant) -> Result<View> {
    match timeout_at(deadline, run).await {
        Ok(result) if Instant::now() < deadline => Ok(result?),
        _ => Ok(View::Unavailable),
    }
}

#[tokio::test]
async fn expired_route_cannot_deliver_terminal_or_validation_error() -> Result<()> {
    let mut route = crate::chess::Route {
        fen: crate::chess::fen(&crate::chess::position("")?),
        moves: ["f2f3", "e7e5", "g2g4", "d8h4"].map(String::from).into(),
    };
    let expired = Instant::now() - Duration::from_secs(8);
    assert!(matches!(read_from(route.clone(), Instant::now()).await?, View::Terminal));
    assert!(matches!(read_from(route.clone(), expired).await?, View::Unavailable));
    route.moves.push("e2e4".into());
    assert!(read_from(route.clone(), Instant::now()).await.is_err());
    assert!(matches!(read_from(route, expired).await?, View::Unavailable));
    Ok(())
}

#[tokio::test]
async fn delivery_expires_before_physical_release() -> Result<()> {
    let slot = test_hold().await;
    let (release, held) = tokio::sync::oneshot::channel();
    let run = tokio::spawn(async move {
        let _physical = slot;
        let _ = held.await;
        View::Terminal
    });
    let reply = timeout_at(Instant::now() + Duration::from_secs(1),
        deliver(run, Instant::now() + Duration::from_millis(20))).await??;
    assert!(matches!(reply, View::Unavailable));
    assert!(SLOT.try_acquire().is_err());
    release.send(()).unwrap();
    timeout_at(Instant::now() + Duration::from_secs(1), drain()).await?;
    Ok(())
}

#[tokio::test]
async fn expired_supervisor_skips_model_launch() -> Result<()> {
    let route = crate::chess::Route {
        fen: crate::chess::fen(&crate::chess::position("")?),
        moves: vec![],
    };
    let moves = crate::chess::legal(&crate::chess::position("")?);
    let launches = std::cell::Cell::new(0);
    let launch = |_: &mut Command| {
        launches.set(launches.get() + 1);
        Command::new("/bin/sh")
            .args(["-c", "cat >/dev/null; exit 75"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    };

    // The supervisor's first poll can come after admission and delivery expiry.
    let expired = evaluate(route.clone(), &moves, Instant::now(), launch).await?;
    assert_eq!(launches.get(), 0, "expired supervisor launched a worker");
    assert!(matches!(expired, View::Unavailable));
    let fresh = evaluate(route, &moves, Instant::now() + Duration::from_secs(8), launch).await?;
    assert_eq!(launches.get(), 1);
    assert!(matches!(fresh, View::Busy));
    Ok(())
}

async fn evaluate(
    route: crate::chess::Route,
    moves: &[String],
    deadline: Instant,
    launch: impl FnOnce(&mut Command) -> std::io::Result<tokio::process::Child>,
) -> Result<View> {
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(View::Unavailable);
    };
    let root = PathBuf::from(home).join("Library/Application Support/Tempo Lean/Maia3");
    let mut command = Command::new(root.join("venv/bin/python"));
    command
        .args(["-c", include_str!("../tools/opening_maia.py")])
        .arg(&root)
        .arg(crate::maia_model::WORKER)
        .arg(crate::maia_model::CONTRACT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let payload = serde_json::to_vec(&route)?;
    // Waiting for the supervisor to be polled consumes the original budget.
    if Instant::now() >= deadline {
        return Ok(View::Unavailable);
    }
    let mut child = launch(&mut command)?;
    use tempo_activity_wire::{Operation, Outcome};
    let _observed_child = tempo_activity_wire::observe_child(tempo_activity_wire::Operation::OpeningModel, child.id());
    let activity = tempo_activity_wire::PhysicalWork::start(Operation::OpeningModel);
    let mut input = child.stdin.take().expect("piped input");
    let mut out = child
        .stdout
        .take()
        .expect("piped output")
        .take(MAX_REPLY as u64 + 1);
    let exchange = async {
        let mut bytes = Vec::new();
        let send = async move {
            if Instant::now() >= deadline { return Err(std::io::ErrorKind::TimedOut.into()); }
            input.write_all(&payload).await?;
            input.shutdown().await
        };
        let (_, _) = tokio::try_join!(send, out.read_to_end(&mut bytes))?;
        ensure!(bytes.len() <= MAX_REPLY, "Maia response exceeded its limit");
        let status = child.wait().await?;
        if Instant::now() >= deadline { return Ok(View::Unavailable); }
        if status.code() == Some(75) {
            return Ok(View::Busy);
        }
        ensure!(status.success(), "Maia analysis did not complete");
        let probabilities: BTreeMap<String, f64> = serde_json::from_slice(&bytes)?;
        ensure!(
            probabilities.len() == moves.len()
                && moves.iter().all(|movement| probabilities
                    .get(movement)
                    .is_some_and(|p| (0.0..=1.0).contains(p)))
                && (probabilities.values().sum::<f64>() - 1.0).abs() < 1e-8,
            "Maia returned an incomplete distribution"
        );
        Ok(View::Ready { probabilities })
    };
    let view = match timeout_at(deadline, exchange).await {
        Ok(Ok(view)) if Instant::now() < deadline => view,
        Ok(Ok(_)) => View::Unavailable, // A successful exchange already reaped the child.
        _ => {
            let _ = child.start_kill();
            child.wait().await?;
            View::Unavailable
        }
    };
    let outcome = match &view {
        View::Ready { .. } | View::Terminal => Outcome::Ok,
        View::Busy => Outcome::Busy,
        View::Unavailable => Outcome::Failed,
    };
    activity.finish(outcome);
    Ok(view)
}

pub(crate) fn profile_identity() -> String {
    crate::chess::id(&[crate::maia_model::CONTRACT, crate::maia_model::WORKER, include_str!("../tools/opening_maia.py")])
}

#[cfg(test)]
pub(crate) async fn test_hold() -> tokio::sync::SemaphorePermit<'static> {
    SLOT.acquire().await.expect("Maia admission")
}
