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
    let board = crate::chess::board_at(&route, route.moves.len())?;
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
        evaluate(route, &moves, deadline)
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

async fn evaluate(route: crate::chess::Route, moves: &[String], deadline: Instant) -> Result<View> {
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(View::Unavailable);
    };
    let root = PathBuf::from(home).join("Library/Application Support/Tempo Lean/Maia3");
    let mut child = Command::new(root.join("venv/bin/python"))
        .args(["-c", include_str!("../tools/opening_maia.py")])
        .arg(&root)
        .arg(crate::maia_model::WORKER)
        .arg(crate::maia_model::CONTRACT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    use tempo_activity_wire::{Operation, Outcome};
    let _observed_child = tempo_activity_wire::observe_child(tempo_activity_wire::Operation::OpeningModel, child.id());
    let activity = tempo_activity_wire::PhysicalWork::start(Operation::OpeningModel);
    let mut input = child.stdin.take().expect("piped input");
    let mut out = child
        .stdout
        .take()
        .expect("piped output")
        .take(MAX_REPLY as u64 + 1);
    let payload = serde_json::to_vec(&route)?;
    let exchange = async {
        let mut bytes = Vec::new();
        let send = async move {
            input.write_all(&payload).await?;
            input.shutdown().await
        };
        let (_, _) = tokio::try_join!(send, out.read_to_end(&mut bytes))?;
        ensure!(bytes.len() <= MAX_REPLY, "Maia response exceeded its limit");
        let status = child.wait().await?;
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
        Ok(Ok(view)) => view,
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
