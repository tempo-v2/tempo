#[cfg(test)]
use super::CURRENT_MODEL;
use super::{Forecast, Projection, Scan, revision};
use crate::http_result::{ApiError, ApiResult};
use crate::{db::Database, catalog, chess, db};
use anyhow::{Context, Result, ensure};
use axum::{Json, http::StatusCode};
#[cfg(test)]
use rusqlite::Connection;
use serde::Serialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Semaphore, watch},
};

const BYTES: usize = 32 * 1024 * 1024;
const BUDGET: Duration = Duration::from_secs(300);
static SLOT: Semaphore = Semaphore::const_new(1);

pub(crate) async fn drain() {
    let _physical_worker = SLOT.acquire().await;
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanFailure {
    #[serde(rename = "coverage_busy")]
    Busy,
    #[serde(rename = "coverage_timeout")]
    Timeout,
    #[serde(rename = "coverage_too_large")]
    TooLarge,
    #[serde(rename = "coverage_cancelled")]
    Cancelled,
}

impl ScanFailure {
    pub fn status(self) -> StatusCode {
        match self {
            Self::Busy | Self::Cancelled => StatusCode::SERVICE_UNAVAILABLE,
            Self::Timeout => StatusCode::GATEWAY_TIMEOUT,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        }
    }
}
impl std::fmt::Display for ScanFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "A coverage scan is already running. Retry after it finishes.",
            Self::Timeout => "The coverage scan timed out. Retry with a shorter horizon.",
            Self::TooLarge => "Coverage model input or output exceeds 32 MiB.",
            Self::Cancelled => "Coverage scan cancelled.",
        })
    }
}
impl std::error::Error for ScanFailure {}

#[derive(Clone)]
struct Lifetime {
    deadline: Instant,
    caller: watch::Receiver<()>,
    shutdown: watch::Receiver<bool>,
}
impl Lifetime {
    fn check(&self) -> Result<()> {
        ensure!(Instant::now() < self.deadline, ScanFailure::Timeout);
        ensure!(
            self.caller.has_changed().is_ok() && !*self.shutdown.borrow(),
            ScanFailure::Cancelled
        );
        Ok(())
    }

    async fn stopped(mut self) -> ScanFailure {
        tokio::select! {
            _ = tokio::time::sleep_until(self.deadline.into()) => ScanFailure::Timeout,
            _ = self.caller.changed() => ScanFailure::Cancelled,
            _ = self.shutdown.wait_for(|stop| *stop) => ScanFailure::Cancelled,
        }
    }
}

struct Snapshot {
    id: String,
    revision: i64,
    variant_basis: Option<crate::opening_variants::Basis>,
    input: Option<Vec<u8>>,
}

fn check_dataset(scan: &Scan, actual: &str) -> Result<()> {
    if scan.variant.is_some() {
        ensure!(
            scan.dataset.as_deref() == Some(actual),
            crate::opening_variants::DatasetChanged
        );
    } else if let Some(expected) = &scan.dataset {
        ensure!(expected == actual, crate::db::DatasetMismatch);
    }
    Ok(())
}

// Read one coherent identity. Only a cache miss needs the addressed cards.
fn snapshot(path: &Path, scan: &Scan, life: &Lifetime) -> Result<Snapshot> {
    life.check()?;
    let setup = db::ReadSetup {
        deadline: life.deadline.min(Instant::now() + Duration::from_secs(2)),
        cancelled: Default::default(),
        steps: Default::default(),
    };
    let setup_life = life.clone();
    let mut db = Database::read_until(path, Duration::ZERO, &setup, move || setup_life.check().is_err())?;
    let guard = life.clone();
    db.progress_handler(1000, Some(move || guard.check().is_err()));
    let tx = db.transaction()?;
    let dataset = db::dataset(&tx)?;
    check_dataset(scan, &dataset)?;
    catalog::existing_repertoire(&tx, &scan.repertoire, &scan.color)?;
    let revision = revision(&tx, &scan.repertoire)?;
    let variant_basis = scan
        .variant
        .as_ref()
        .map(|id| crate::opening_variants::basis(&tx, &scan.repertoire, &scan.color, id))
        .transpose()?;
    let mut id = super::base_report_id(&dataset, revision, scan)?;
    if let Some(basis) = &variant_basis {
        id = super::variant_report_id(&id, basis)?;
    }
    let cached: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM coverage_report WHERE id=?1)",
        [&id],
        |r| r.get(0),
    )?;
    if cached {
        return Ok(Snapshot {
            id,
            revision,
            variant_basis,
            input: None,
        });
    }
    let mut input = serde_json::to_vec(scan)?;
    input.pop(); // Extend the serialized scan with the addressed worker input.
    if let Some(variant) = &scan.variant {
        let book =
            crate::opening_variants::resolve(&tx, &scan.repertoire, &scan.color, variant, &|| {
                life.check().is_err()
            })?;
        let starts_in_variant = match book.scope(&scan.route, &scan.color)? {
            crate::opening_variants::Scope::Shared(_) => false,
            crate::opening_variants::Scope::Variant(_) => true,
            crate::opening_variants::Scope::Unowned => {
                return Err(crate::opening_variants::UnownedScope.into());
            }
        };
        let flags = if starts_in_variant {
            br#","variant_owned":true,"cards":["#.as_slice()
        } else {
            br#","variant_owned":false,"cards":["#.as_slice()
        };
        input.extend_from_slice(flags);
        for (position, reply) in &book.replies {
            life.check()?;
            append_card(
                &mut input,
                json!({"id":position,"fen":reply.fen,"answers":[reply.movement],
                "quarantined":false}),
            )?;
        }
        for position in &book.quarantined {
            life.check()?;
            if let Some(fen) = book.shared_fen(position) {
                append_card(
                    &mut input,
                    json!({"id":position,"fen":fen,"answers":[],"quarantined":true}),
                )?;
            }
        }
        if input.last() == Some(&b',') {
            input.pop();
        }
        input.extend_from_slice(br#"],"shared":"#);
        let shared = serde_json::to_vec(&book.shared_fens().collect::<Vec<_>>())?;
        let local = serde_json::to_vec(&book.local_fens().collect::<Vec<_>>())?;
        let local_field = br#","local":"#;
        ensure!(
            input.len() + shared.len() + local_field.len() + local.len() < BYTES,
            ScanFailure::TooLarge
        );
        input.extend(shared);
        input.extend_from_slice(local_field);
        input.extend(local);
        input.push(b'}');
    } else {
        input.extend_from_slice(br#","cards":["#);
        let replies = catalog::coverage_forecast_replies(&tx, &scan.repertoire, &scan.color, &|| life.check())?;
        for reply in replies {
            life.check()?;
            append_card(&mut input, reply)?;
        }
        if input.last() == Some(&b',') {
            input.pop();
        }
        input.extend_from_slice(b"]}");
    }
    Ok(Snapshot {
        id,
        revision,
        variant_basis,
        input: Some(input),
    })
}

fn append_card(input: &mut Vec<u8>, card: impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(&card)?;
    ensure!(
        input.len() + bytes.len() + 2 <= BYTES,
        ScanFailure::TooLarge
    );
    input.extend_from_slice(&bytes);
    input.push(b',');
    Ok(())
}

#[cfg(test)]
pub(crate) struct ProcessFixture {
    pub path: PathBuf,
    pub spawned: tokio::sync::oneshot::Sender<u32>,
    pub reaping: tokio::sync::oneshot::Sender<()>,
    pub release: tokio::sync::oneshot::Receiver<()>,
    pub reaped: tokio::sync::oneshot::Sender<()>,
}

#[cfg(test)]
static PROCESS_FIXTURE: std::sync::Mutex<Option<ProcessFixture>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn hold_shutdown_reaper(fixture: ProcessFixture) {
    *PROCESS_FIXTURE.lock().unwrap() = Some(fixture);
}

async fn evaluate(
    mut command: Command,
    input: &[u8],
    life: &Lifetime,
    #[cfg(test)] fixture: Option<ProcessFixture>,
) -> Result<Vec<u8>> {
    life.check()?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Maia is unavailable. Check the Tempo host model setup.")?;
    use tempo_activity_wire::{Operation, Outcome};
    let _observed_child = tempo_activity_wire::observe_child(tempo_activity_wire::Operation::CoverageModel, child.id());
    let activity = tempo_activity_wire::PhysicalWork::start(Operation::CoverageModel);
    #[cfg(test)]
    let held_reap = fixture.map(|fixture| {
        let _ = fixture.spawned.send(child.id().expect("fixture child started"));
        (fixture.reaping, fixture.release, fixture.reaped)
    });
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let exchange = async {
        let write = async move {
            stdin.write_all(input).await?;
            Ok::<_, anyhow::Error>(())
        };
        let read = async move {
            let mut bytes = Vec::new();
            stdout
                .take(BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .await?;
            ensure!(bytes.len() <= BYTES, ScanFailure::TooLarge);
            Ok::<_, anyhow::Error>(bytes)
        };
        let (_, bytes) = tokio::try_join!(write, read)?;
        let status = child.wait().await?;
        ensure!(status.code() != Some(75), ScanFailure::Busy);
        ensure!(
            status.success(),
            "Maia could not finish this scan. Check the host model setup and retry."
        );
        Ok(bytes)
    };
    let result = tokio::select! {
        biased;
        reason=life.clone().stopped()=>Err(reason.into()),
        result=exchange=>result,
    };
    if result.is_err() {
        let _ = child.start_kill();
        #[cfg(test)]
        let reaped = if let Some((reaping, release, reaped)) = held_reap {
            let _ = reaping.send(());
            let _ = tokio::time::timeout(Duration::from_secs(5), release).await;
            Some(reaped)
        } else {
            None
        };
        if let Err(error) = child.wait().await {
            activity.finish(Outcome::Failed);
            return Err(error.into());
        }
        #[cfg(test)]
        if let Some(reaped) = reaped {
            let _ = reaped.send(());
        }
    }
    activity.finish(if result.is_ok() { Outcome::Ok } else { Outcome::Failed });
    result
}

fn model_command() -> Result<Command> {
    let root = PathBuf::from(std::env::var_os("HOME").context("Missing home directory")?)
        .join("Library/Application Support/Tempo Lean/Maia3");
    let mut command = Command::new(root.join("venv/bin/python"));
    command
        .arg("-c")
        .arg(include_str!("../../tools/coverage.py"))
        .arg(&root)
        .arg(crate::maia_model::CONTRACT)
        .arg(crate::maia_model::WORKER);
    Ok(command)
}

/// The combined projection supplies its own immutable input to the same
/// bounded, isolated model evaluator used by the single-book scan.
pub(super) async fn model(
    input: &[u8],
    shutdown: watch::Receiver<bool>,
    deadline: Instant,
) -> Result<Vec<u8>> {
    ensure!(input.len() <= BYTES, ScanFailure::TooLarge);
    let _permit = SLOT.try_acquire().map_err(|_| ScanFailure::Busy)?;
    let (_owner, caller) = watch::channel(());
    evaluate(model_command()?, input, &Lifetime {
        deadline: deadline.min(Instant::now() + BUDGET),
        caller,
        shutdown,
    }, #[cfg(test)] None).await
}

fn run(
    database: &Path,
    writer: &crate::writer::Writer,
    mut scan: Scan,
    life: Lifetime,
) -> Result<String> {
    life.check()?;
    ensure!(
        scan.through > 0 && scan.through <= 100 && scan.route.moves.len() <= 200,
        "Choose a horizon from 1 to 100 and a starting line of at most 200 plies."
    );
    scan.route.fen = chess::fen(&chess::position(&scan.route.fen)?);
    chess::board_at(&scan.route, scan.route.moves.len())?;
    let snapshot = snapshot(database, &scan, &life);
    life.check()?;
    let mut snapshot = snapshot?;
    let Some(input) = snapshot.input.take() else { return Ok(snapshot.id) };
    let command = model_command()?;
    // The service reactor can stop after the client disconnects during shutdown.
    // Keep a process driver alive until this physical worker reaps its child.
    let child_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    #[cfg(test)]
    let fixture = {
        let mut fixture = PROCESS_FIXTURE.lock().unwrap();
        if fixture.as_ref().is_some_and(|fixture| fixture.path == database) {
            fixture.take()
        } else {
            None
        }
    };
    #[cfg(test)]
    let command = if fixture.is_some() {
        let mut fixture_command = Command::new("/bin/sleep");
        fixture_command.arg("30");
        fixture_command
    } else {
        command
    };
    let bytes = child_runtime.block_on(evaluate(
        command, &input, &life,
        #[cfg(test)]
        fixture,
    ))?;
    child_runtime.block_on(publish(writer, scan, snapshot, life, &bytes))
}

async fn publish(
    writer: &crate::writer::Writer,
    scan: Scan,
    snapshot: Snapshot,
    life: Lifetime,
    bytes: &[u8],
) -> Result<String> {
    life.check()?;
    let Snapshot { id, revision: expected, variant_basis, .. } = snapshot;
    let forecast: Forecast = serde_json::from_slice(bytes)?;
    ensure!(forecast.model.is_current(), "Unexpected forecast model");
    let projection = Projection::prepare(&forecast)?;
    let report = serde_json::to_string(&forecast)?;
    let reach = serde_json::to_string(&forecast.reach)?;
    let card_count = forecast.reach.len();
    life.check()?;
    let request = serde_json::to_string(&scan)?;
    let guard = life.clone();
    let result = writer.optional_transaction_for_caller(life.deadline, Some(life.caller.clone()), move |tx| {
        guard.check()?;
        check_dataset(&scan, &db::dataset(tx)?)?;
        ensure!(
            revision(tx, &scan.repertoire)? == expected,
            crate::catalog::Stale
        );
        if let (Some(variant), Some(expected)) = (&scan.variant, &variant_basis) {
            ensure!(
                crate::opening_variants::basis(tx, &scan.repertoire, &scan.color, variant)?
                    == *expected,
                crate::catalog::Stale
            );
        }
        let before = tx.total_changes();
        if tx.execute(
            "INSERT OR IGNORE INTO coverage_report VALUES(?1,?2,?3,?4,?5)",
            (
                &id,
                &scan.repertoire,
                expected,
                request,
                report,
            ),
        )? != 0
        {
            projection.insert(tx, &id)?;
            if let (Some(variant), Some(basis)) = (&scan.variant, &variant_basis) {
                tx.execute(
                    "INSERT INTO coverage_variant_report VALUES(?1,?2,?3,?4)",
                    (&id, variant, basis.lines, basis.variant),
                )?;
            } else {
                tx.execute(
                    "INSERT INTO coverage_rank_input VALUES(?1,?2,?3)",
                    (&id, reach, card_count),
                )?;
            }
        }
        ensure!(
            tx.total_changes() - before <= 128,
            "Coverage publication exceeds row budget"
        );
        guard.check()?;
        Ok(id)
    }).await;
    if let Err(error) = &result {
        life.check()?;
        ensure!(!error.is::<crate::writer::Unavailable>(), ScanFailure::Busy);
    }
    result
}

pub(crate) struct ScanAdmission {
    permit: tokio::sync::SemaphorePermit<'static>,
    received: Instant,
}

impl ScanAdmission {
    pub(crate) fn reserve() -> Result<Self> {
        let received = Instant::now();
        let permit = SLOT.try_acquire().map_err(|_| ScanFailure::Busy)?;
        Ok(Self { permit, received })
    }

    pub(crate) fn receive_by(&self) -> Instant {
        self.received + Duration::from_millis(750)
    }
}

pub(crate) async fn start(
    database: std::path::PathBuf,
    writer: crate::writer::Writer,
    shutdown: watch::Receiver<bool>,
    admission: ScanAdmission,
    scan: Scan,
) -> ApiResult {
    let id = prepare(database, writer, shutdown, admission, scan).await?;
    Ok(Json(json!({"id":id})))
}

pub(super) async fn prepare(
    database: PathBuf,
    writer: crate::writer::Writer,
    shutdown: watch::Receiver<bool>,
    admission: ScanAdmission,
    scan: Scan,
) -> Result<String, ApiError> {
    let ScanAdmission { permit, received } = admission;
    let (owner, caller) = watch::channel(());
    let life = Lifetime {
        deadline: received + BUDGET,
        caller,
        shutdown,
    };
    let deadline = life.deadline;
    let worker = super::spawn_phase("coverage-scan", permit.into(), move || {
        run(&database, &writer, scan, life)
    }).map_err(ApiError)?;
    let result = tokio::time::timeout_at(deadline.into(), worker)
        .await
        .map_err(|_| ApiError(ScanFailure::Timeout.into()))?
        .map_err(ApiError)?;
    drop(owner);
    result.map_err(ApiError)
}

#[cfg(test)]
mod tests;
