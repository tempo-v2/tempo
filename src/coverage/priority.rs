//! Published Priority Gaps generations and addressed authoring handoff.
use std::collections::BTreeSet;

use crate::http_result::{ApiError, ApiResult, ViewResult};
use crate::{db::Database, catalog, db, games, optional_read, writer};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use crate::chess;
use crate::chess::Route;

use super::{
    PRIORITY_HORIZON,
    combined::{self, GapEvidence},
};

const FALLBACK_PRIOR: f64 = 20.0;
const ARCHIVE_INPUT_VERSION: &str = "combined-recent-horizon-v4";
pub(crate) const WORK_LIMIT: Duration = Duration::from_secs(600);
static PREPARATION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Serialize, PartialEq, Eq)]
struct Basis {
    dataset: String,
    day: String,
    openings: i64,
    archive: i64,
    variants: i64,
    exclusions: i64,
    archive_input: &'static str,
    model: &'static str,
    forecast_input: &'static str,
}

impl Basis {
    fn authoring(&self) -> AuthoringBasis {
        AuthoringBasis {
            replies: self.openings,
            variants: self.variants,
            exclusions: self.exclusions,
        }
    }
}

fn basis(db: &Connection) -> Result<Basis> {
    Ok(Basis {
        dataset: db::dataset(db)?,
        day: crate::daily_store::day_at(chrono::Utc::now().timestamp())?,
        openings: crate::opening_book::revision(db)?,
        archive: games::coverage_archive_revision(db)?,
        variants: crate::opening_variants::coverage_revision(db)?,
        exclusions: super::exclusion::revision(db)?,
        archive_input: ARCHIVE_INPUT_VERSION,
        model: super::CURRENT_MODEL,
        forecast_input: super::FORECAST_INPUT_VERSION,
    })
}

async fn reclaim(writer: &writer::Writer, deadline: Instant) -> Result<()> {
    loop {
        let more = writer.optional_transaction(deadline, |tx| {
            let retired: Option<String> = tx.query_row(
                "SELECT generation FROM priority_gap_stage
                 WHERE published=0 OR sequence NOT IN(
                    SELECT sequence FROM priority_gap_stage WHERE published=1 ORDER BY sequence DESC LIMIT 2
                 ) ORDER BY sequence LIMIT 1", [], |row| row.get(0),
            ).optional()?;
            let Some(retired) = retired else { return Ok(false) };
            let removed = tx.execute(
                "DELETE FROM priority_gap_row WHERE generation=?1 AND ordinal IN(
                    SELECT ordinal FROM priority_gap_row WHERE generation=?1 ORDER BY ordinal LIMIT 96
                 )", [&retired],
            )?;
            if removed == 0 {
                tx.execute("DELETE FROM priority_gap_stage WHERE generation=?1", [&retired])?;
            }
            Ok(true)
        }).await?;
        if !more {
            return Ok(());
        }
    }
}

#[derive(Deserialize, Serialize)]
struct RankedGap {
    pub position: String,
    pub color: String,
    pub score: f64,
    pub maia: Option<f64>,
    pub encounters: Option<u64>,
    #[serde(default)]
    last_played: Option<String>,
    #[serde(default)]
    opponent_first: bool,
    pub reached_anchor: Option<u64>,
    pub distinct_games: Option<u64>,
    pub provisional: bool,
    #[serde(default)]
    combined: bool,
    #[serde(default)]
    archive_input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destinations: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authority: Option<AuthoringBasis>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    variant_witnesses: Vec<combined::VariantWitness>,
    #[serde(default)]
    proof: Option<BTreeSet<String>>,
}

impl RankedGap {
    fn combined(evidence: GapEvidence) -> Self {
        Self {
            position: evidence.position,
            color: evidence.color,
            maia: evidence.maia,
            encounters: evidence.encounters,
            opponent_first: evidence.weighted > 0.,
            last_played: evidence.last_played.map(|day| day.to_string()),
            reached_anchor: evidence.games,
            proof: evidence.proof,
            combined: true,
            archive_input: ARCHIVE_INPUT_VERSION.into(),
            route: Some(evidence.route),
            destination: evidence.destination,
            destinations: Some(evidence.destinations),
            authority: None,
            variant_witnesses: evidence.variant_witnesses,
            distinct_games: evidence.encounters,
            score: score(
                evidence.maia,
                evidence.games,
                evidence.encounters,
                evidence.weighted,
                evidence.exposure,
            ),
            provisional: evidence.maia.is_none()
                || evidence.games.is_none()
                || evidence.forecast_incomplete,
        }
    }

    fn public(&self) -> Value {
        json!({"position":self.position,"color":self.color,"score":self.score,"maia":self.maia,
            "last_played":self.last_played,"encounters":self.encounters,"reached_anchor":self.reached_anchor,"distinct_games":self.distinct_games,
            "provisional":self.provisional,"route":self.route,"destination":self.destination,"destinations":self.destinations})
    }
}

#[derive(Debug)]
struct SetupExpired;

impl std::fmt::Display for SetupExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Priority Gaps reader setup timed out")
    }
}

fn preparation_reader(
    path: &std::path::Path,
    deadline: Instant,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<Connection> {
    let setup = db::ReadSetup {
        deadline: deadline.min(Instant::now() + Duration::from_secs(2)),
        cancelled: Default::default(),
        steps: Default::default(),
    };
    let stopped = move || Instant::now() >= deadline || *shutdown.borrow();
    let db =
        Database::read_until(path, Duration::ZERO, &setup, stopped.clone()).map_err(|error| {
            if Instant::now() >= setup.deadline {
                error.context(SetupExpired)
            } else {
                error
            }
        })?;
    db.progress_handler(1000, Some(stopped));
    Ok(db)
}

async fn prepare(
    permit: super::PhasePermit,
    path: PathBuf,
    writer: writer::Writer,
    expected_dataset: String,
    nightly: Option<String>,
    deadline: Instant,
) -> Result<()> {
    let shutdown = writer.stopping();
    let stopped = || Instant::now() >= deadline || *shutdown.borrow();
    let (captured, sides, through, input) = {
        let scope_path = path.clone();
        let expected_day = nightly.clone();
        let stop = shutdown.clone();
        super::spawn_phase("coverage-capture", permit.clone(), move || -> Result<_> {
            let mut db = preparation_reader(&scope_path, deadline, stop.clone())?;
            let tx = db.transaction()?;
            let captured = basis(&tx)?;
            ensure!(captured.dataset == expected_dataset, db::DatasetMismatch);
            ensure!(
                expected_day.is_none_or(|day| captured.day == day),
                catalog::Stale
            );
            let sides = combined::capture(&tx, &|| Instant::now() >= deadline || *stop.borrow())?;
            let through = games::pattern_high_water(&tx)?;
            tx.commit()?;
            ensure!(
                Instant::now() < deadline && !*stop.borrow(),
                optional_read::Unavailable
            );
            let input =
                serde_json::to_vec(&std::collections::BTreeMap::from([("combined", &sides)]))?;
            Ok((captured, sides, through, input))
        })?
        .await??
    };
    ensure!(!stopped(), optional_read::Unavailable);
    let archive_revision = captured.archive;
    let openings = captured.openings;
    let variants = captured.variants;
    let day = captured.day.clone();
    let game_stop = shutdown.clone();
    let archive = super::spawn_phase("coverage-archive", permit.clone(), move || {
        let stopped = || Instant::now() >= deadline || *game_stop.borrow();
        let project = || -> Result<_> {
            let mut db = preparation_reader(&path, deadline, game_stop.clone())?;
            let tx = db.transaction()?;
            ensure!(
                crate::opening_book::revision(&tx)? == openings
                    && crate::opening_variants::coverage_revision(&tx)? == variants,
                catalog::Stale
            );
            let book = crate::opening_book::Book::capture_for_coverage(&tx, &stopped)?;
            tx.commit()?;
            combined::archive(
                &mut db,
                &sides,
                &day,
                through,
                archive_revision,
                &book,
                &stopped,
            )
        };
        let observed = project().ok();
        (sides, observed)
    })?;
    let wait_until = deadline.min(Instant::now() + Duration::from_secs(180));
    let model = loop {
        if stopped() {
            break None;
        }
        match super::scan::model(&input, shutdown.clone(), deadline).await {
            Ok(output) => {
                break Some(output);
            }
            Err(error)
                if matches!(
                    error.downcast_ref::<super::scan::ScanFailure>(),
                    Some(super::scan::ScanFailure::Busy)
                ) && Instant::now() < wait_until
                    && !stopped() =>
            {
                let mut stop = shutdown.clone();
                tokio::select! {
                    _ = tokio::time::sleep_until(wait_until.min(Instant::now() + Duration::from_secs(5)).into()) => {
                        if Instant::now() >= wait_until { break None; }
                    }
                    _ = stop.changed() => break None,
                }
            }
            Err(error) => {
                eprintln!("Priority Gaps Maia forecast unavailable: {error:#}");
                break None;
            }
        }
    };
    // Even a cancelled model must join its physical archive peer before releasing the permit.
    let (sides, archive) = archive.await?;
    ensure!(!stopped(), optional_read::Unavailable);
    let project_stop = shutdown.clone();
    let authority = captured.authoring();
    let (rows, summary) = super::spawn_phase("coverage-projection", permit.clone(), move || -> Result<_> {
        let stopped = || Instant::now() >= deadline || *project_stop.borrow();
        ensure!(!stopped(), optional_read::Unavailable);
        let model = model.and_then(|output| {
            let parsed = combined::ModelReport::decode(&output);
            if let Err(error) = &parsed {
                eprintln!("Priority Gaps Maia report unavailable: {error:#}");
            }
            parsed.ok()
        });
        let (evidence, summary) = combined::projection(sides, model, archive, &stopped)?;
        let mut rows = evidence
            .into_iter()
            .map(RankedGap::combined)
            .collect::<Vec<_>>();
        for row in &mut rows {
            row.authority = Some(authority.clone());
        }
        ensure!(!stopped(), optional_read::Unavailable);
        rows.sort_by(compare_rows);
        let mut encoded_bytes = 0;
        let mut encoded = Vec::with_capacity(rows.len());
        for row in rows {
            ensure!(!stopped(), optional_read::Unavailable);
            let entry = serde_json::to_string(&row)?;
            encoded_bytes += entry.len();
            ensure!(
                encoded_bytes <= combined::MAX_OUTPUT_BYTES,
                "Priority gap projection exceeds its byte budget"
            );
            encoded.push(entry);
        }
        Ok((encoded, summary))
    })?
    .await??;
    ensure!(!stopped(), optional_read::Unavailable);
    publish(&writer, deadline, captured, nightly, rows, summary).await
}

async fn publish(
    writer: &writer::Writer,
    deadline: Instant,
    captured: Basis,
    nightly: Option<String>,
    rows: Vec<String>,
    summary: Vec<combined::SideSummary>,
) -> Result<()> {
    reclaim(writer, deadline).await?;
    let generation = format!("{:032x}", rand::random::<u128>());
    let key = generation.clone();
    writer
        .optional_transaction(deadline, move |tx| {
            tx.execute(
                "INSERT INTO priority_gap_stage(generation) VALUES(?1)",
                [&key],
            )?;
            Ok(())
        })
        .await?;
    let total = rows.len();
    let mut rows = rows.into_iter();
    for batch in 0..total.div_ceil(96) {
        let entries = rows.by_ref().take(96).collect::<Vec<_>>();
        let key = generation.clone();
        writer.optional_transaction(deadline, move |tx| {
            let next = batch * 96 + entries.len();
            ensure!(tx.execute(
                "UPDATE priority_gap_stage SET next_ordinal=?2 WHERE generation=?1 AND next_ordinal=?3 AND published=0",
                (&key, next, batch * 96),
            )? == 1, catalog::Stale);
            for (index, data) in entries.into_iter().enumerate() {
                tx.execute("INSERT INTO priority_gap_row VALUES(?1,?2,?3)", (&key, batch * 96 + index, data))?;
            }
            Ok(())
        }).await?;
    }
    let summary = serde_json::to_string(
        &json!({"sides":summary,"prepared_at":chrono::Utc::now().to_rfc3339()}),
    )?;
    let encoded_basis = serde_json::to_string(&captured)?;
    writer.optional_transaction(deadline, move |tx| {
        ensure!(basis(tx)? == captured, catalog::Stale);
        ensure!(tx.execute(
            "UPDATE priority_gap_stage SET published=1 WHERE generation=?1 AND next_ordinal=?2 AND published=0",
            (&generation, total),
        )? == 1, catalog::Stale);
        tx.execute(
            "INSERT OR REPLACE INTO priority_gap_head VALUES(1,?1,?2,?3,?4)",
            (&generation, encoded_basis, summary, total),
        )?;
        if let Some(day) = nightly {
            ensure!(tx.execute(
                "UPDATE coverage_nightly SET status='ready' WHERE singleton=1 AND day=?1 AND status='preparing'", [day],
            )? == 1, catalog::Stale);
        }
        Ok(())
    }).await
}

pub(crate) async fn drain() {
    let _permit = PREPARATION.acquire().await;
}

pub(crate) fn selected(
    db: &Connection,
    generation: &str,
    ordinal: usize,
    repertoire: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<(super::Scan, i64, super::Gap)> {
    selected_owner(
        db,
        published_gap(db, generation, ordinal)?,
        repertoire,
        stopped,
    )
}

/// Validate every contributing path for a durable edit, including a
/// transposition other than the lead-in shown on the board.
pub(crate) fn authoring_proof(
    db: &Connection,
    generation: &str,
    ordinal: usize,
    withheld: &[String],
) -> Result<Option<BTreeSet<String>>> {
    let row = published_gap(db, generation, ordinal)?;
    ensure!(
        !row_withheld(&row, withheld, &|| Ok(()))?,
        crate::study_disclosure::OpeningAnswerWithheld
    );
    let mut proof = row.proof;
    if let Some(proof) = &mut proof {
        proof.insert(row.position);
        if let Some(route) = &row.route {
            chess::visit_route(route, |_, board, _| {
                proof.insert(chess::position_id(board));
                Ok(())
            })?;
        }
    }
    Ok(proof)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AuthoringBasis {
    replies: i64,
    variants: i64,
    exclusions: i64,
}
impl AuthoringBasis {
    pub(crate) fn capture(db: &Connection) -> Result<Self> {
        Ok(Self {
            replies: crate::opening_book::revision(db)?,
            variants: crate::opening_variants::coverage_revision(db)?,
            exclusions: super::exclusion::revision(db)?,
        })
    }

    pub(crate) fn recheck(&self, db: &Connection) -> Result<()> {
        let current = Self::capture(db)?;
        ensure!(self == &current, catalog::Stale);
        Ok(())
    }
}

pub(crate) fn check_reply(
    db: &Connection,
    color: &str,
    position: &str,
    target: &str,
    movement: &str,
) -> Result<()> {
    if super::exclusion::covers_edge(db, color, position, target, movement)? {
        return Err(anyhow::Error::new(catalog::Stale)
            .context("Restore this move to coverage before saving it here."));
    }
    Ok(())
}

pub(crate) fn check_destination(db: &Connection, base: &str, color: &str) -> Result<()> {
    catalog::existing_repertoire(db, base, color).map_err(|error| {
        if error.is::<catalog::MissingRepertoire>() {
            error
                .context(catalog::Stale)
                .context("This destination is no longer available. Choose another repertoire.")
        } else {
            error
        }
    })
}

fn published_gap(db: &Connection, generation: &str, ordinal: usize) -> Result<RankedGap> {
    let payload: Option<String> = db
        .query_row(
            "SELECT gap.payload FROM priority_gap_row AS gap
             JOIN priority_gap_stage AS stage ON stage.generation=gap.generation
             WHERE gap.generation=?1 AND gap.ordinal=?2
               AND stage.published=1 AND gap.ordinal<stage.next_ordinal",
            (generation, ordinal),
            |row| row.get(0),
        )
        .optional()?;
    let Some(payload) = payload else {
        return Err(catalog::Stale.into());
    };
    Ok(serde_json::from_str(&payload)?)
}

fn selected_owner(
    db: &Connection,
    row: RankedGap,
    repertoire: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<(super::Scan, i64, super::Gap)> {
    let route = row.route.ok_or(catalog::Stale)?;
    let captured = row.authority.ok_or(catalog::Stale)?;
    ensure!(row.combined, catalog::Stale);
    let board = chess::board_at(&route, route.moves.len())?;
    ensure!(
        chess::color_name(board.turn()) == row.color
            && chess::within_learner_horizon(&board, board.turn(), PRIORITY_HORIZON)
            && chess::position_id(&board) == row.position,
        catalog::Stale
    );
    let base = crate::opening_variants::coverage_base(db, repertoire, &row.color)?;
    let variant = base.as_ref().map(|_| repertoire.to_owned());
    let base = base.unwrap_or_else(|| repertoire.to_owned());
    check_destination(db, &base, &row.color)?;
    if row.archive_input != ARCHIVE_INPUT_VERSION || captured != AuthoringBasis::capture(db)? {
        combined::revalidate(
            db,
            &row.color,
            &route,
            &row.position,
            &row.variant_witnesses,
            stopped,
        )?;
    }
    let revision = super::revision(db, &base)?;
    chess::visit_route(&route, |_, board, movement| {
        ensure!(!stopped(), optional_read::Unavailable);
        check_reply(
            db,
            &row.color,
            &chess::position_id(board),
            repertoire,
            &chess::uci(movement),
        )
    })?;
    if variant.is_none() {
        ensure!(
            catalog::current_opening_reply(db, &base, &row.position)?.is_none(),
            catalog::Stale
        );
    }
    Ok((
        super::Scan {
            repertoire: base,
            color: row.color,
            variant,
            dataset: None,
            route,
            through: PRIORITY_HORIZON,
        },
        revision,
        super::Gap {
            fen: chess::fen(&board),
            variant_owned: false,
            moves: vec![],
            alternate_routes: vec![],
            probability: row.maia.unwrap_or_default(),
        },
    ))
}

pub(crate) async fn refresh(
    path: PathBuf, writer: writer::Writer, admission: optional_read::Admission,
    dataset: String, received: Instant,
) -> ApiResult {
    let deadline = received + WORK_LIMIT;
    let actual = admission.project(
        path.clone(), optional_read::VM_BUDGET,
        |db, _| db::dataset(db),
        |actual, _, _| Ok(actual),
    ).await.map_err(ApiError)?;
    if Instant::now() >= deadline {
        return Err(ApiError(optional_read::Unavailable.into()));
    }
    if actual != dataset {
        return Err(ApiError(db::DatasetMismatch.into()));
    }
    if let Ok(permit) = PREPARATION.try_acquire() {
        tokio::spawn(async move {
            if let Err(error) = prepare(permit.into(), path, writer, dataset, None, deadline).await {
                eprintln!("Priority gap preparation unavailable: {error:#}");
            }
        });
    }
    Ok(axum::Json(json!({"status":"preparing"})))
}

fn nightly_state(db: &Connection) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT day,status FROM coverage_nightly WHERE singleton=1",
            [],
            |row| Ok(json!({"day":row.get::<_, String>(0)?,"status":row.get::<_, String>(1)?})),
        )
        .optional()?)
}

/// The caller supplies Queue's published-day fact. Coverage owns the claim and
/// the optional preparation; Queue never waits for either.
pub(crate) async fn run_nightly_until(
    path: PathBuf,
    writer: writer::Writer,
    dataset: String,
    day: String,
    deadline: Instant,
) -> Result<()> {
    let Ok(permit) = PREPARATION.try_acquire() else {
        return Ok(());
    };
    // A dropped scheduler waiter cannot release the slot while a claimed
    // transaction, blocking capture or model reaper still owns physical work.
    tokio::spawn(async move {
        let permit = super::PhasePermit::new(permit);
        let preparation = prepare(permit.clone(), path, writer.clone(), dataset, Some(day.clone()), deadline);
        nightly_turn(&writer, day, deadline, preparation).await
    })
    .await?
}

// A read's fixed data or VM limits are terminal. Only transient capacity,
// lock contention and the shorter per-turn deadlines permit a later retry.
fn interrupted(error: &anyhow::Error) -> bool {
    error.is::<writer::Unavailable>()
        || error.is::<SetupExpired>()
        || matches!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(|e| e.sqlite_error_code()),
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        )
        || matches!(
            error.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::WouldBlock | std::io::ErrorKind::OutOfMemory)
        )
}

async fn nightly_turn(
    writer: &writer::Writer,
    day: String,
    deadline: Instant,
    preparation: impl Future<Output = Result<()>>,
) -> Result<()> {
    if !claim(writer, day.clone(), deadline).await? {
        return Ok(());
    }
    let result = preparation.await;
    if let Err(error) = &result
        && !interrupted(error)
        && Instant::now() < deadline
        && !*writer.stopping().borrow()
    {
        writer
            .optional_transaction(deadline, move |tx| {
                tx.execute(
                    "UPDATE coverage_nightly SET status='unavailable' WHERE singleton=1 AND day=?1 AND status='preparing'",
                    [day],
                )?;
                Ok(())
            })
            .await?;
    }
    result
}

async fn claim(writer: &writer::Writer, claim_day: String, deadline: Instant) -> Result<bool> {
    writer
        .optional_transaction(deadline, move |db| {
            ensure!(
                crate::daily_store::day_at(chrono::Utc::now().timestamp())? == claim_day,
                catalog::Stale
            );
            Ok(db.execute(
                "INSERT INTO coverage_nightly VALUES(1,?1,'preparing')
             ON CONFLICT(singleton) DO UPDATE SET day=excluded.day,status='preparing'
             WHERE coverage_nightly.day < excluded.day OR coverage_nightly.status='preparing'",
                [&claim_day],
            )? == 1)
        })
        .await
}

pub(crate) fn nightly_due(db: &Connection, day: &str) -> Result<bool> {
    Ok(!db.query_row(
        "SELECT EXISTS(SELECT 1 FROM coverage_nightly WHERE singleton=1 AND day=?1 AND status!='preparing')",
        [day], |row| row.get::<_, bool>(0),
    )?)
}

#[derive(Deserialize)]
pub(crate) struct Page {
    dataset: String,
    #[serde(default)]
    offset: usize,
    generation: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Address {
    dataset: String,
    generation: String,
    ordinal: usize,
}

fn row_withheld(
    gap: &RankedGap,
    protected: &[String],
    check: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    if protected.is_empty() {
        return Ok(false);
    }
    let Some(proof) = &gap.proof else {
        return Ok(true);
    };
    if protected.contains(&gap.position)
        || protected.iter().any(|position| proof.contains(position))
    {
        return Ok(true);
    }
    let route = gap.route.as_ref().ok_or(catalog::Stale)?;
    chess::route_crosses_positions(route, protected, check)
}

pub(crate) async fn inspect(
    path: PathBuf,
    address: Address,
    withheld: super::WithheldPositions,
) -> ViewResult {
    optional_read::read_until(
        optional_read::Reader::CoverageGaps,
        path,
        move |db, stopped| {
            let tx = db.transaction()?;
            db::check_dataset(&tx, &address.dataset)?;
            let gap = published_gap(&tx, &address.generation, address.ordinal)?;
            let protected = withheld(&tx)?;
            let check = || {
                ensure!(!stopped(), optional_read::Unavailable);
                Ok(())
            };
            if row_withheld(&gap, &protected, &check)? {
                return Ok(json!({"status":"withheld"}));
            }
            let route = gap.route.ok_or(catalog::Stale)?;
            let captured = gap.authority.ok_or(catalog::Stale)?;
            ensure!(gap.combined, catalog::Stale);
            if gap.archive_input != ARCHIVE_INPUT_VERSION || captured != AuthoringBasis::capture(&tx)? {
                if let Err(error) = combined::revalidate(
                    &tx, &gap.color, &route, &gap.position, &gap.variant_witnesses, stopped,
                ) {
                    ensure!(!stopped(), optional_read::Unavailable);
                    if !error.is::<catalog::Stale>() {
                        return Err(error);
                    }
                    return Ok(json!({"status":"stale","color":gap.color,"position":gap.position,
                        "disclosure_basis":crate::opening_disclosure::basis(&protected),
                        "dataset":address.dataset,"generation":address.generation,"ordinal":address.ordinal}));
                }
            }
            Ok(
                json!({"status":"ready","route":route,"color":gap.color,"position":gap.position,
            "disclosure_basis":crate::opening_disclosure::basis(&protected),
            "dataset":address.dataset,"generation":address.generation,"ordinal":address.ordinal}),
            )
        },
    )
    .await
    .map(crate::json_view::json_view)
    .map_err(ApiError)
}

pub(crate) async fn list(
    path: PathBuf,
    page: Page,
    withheld: super::WithheldPositions,
) -> ViewResult {
    optional_read::read_until(optional_read::Reader::CoverageGaps, path, move |db, stopped| {
        let tx = db.transaction()?;
        let current = basis(&tx)?;
        ensure!(current.dataset == page.dataset, db::DatasetMismatch);
        let encoded_basis = serde_json::to_string(&current)?;
        let input_version = chess::id(&["priority-gap-input-v2", &encoded_basis]);
        let nightly = nightly_state(&tx)?;
        let protected = withheld(&tx)?;
        let disclosure_basis = crate::opening_disclosure::basis(&protected);
        let running = PREPARATION.available_permits() == 0;
        let head: Option<(String, String, String, usize)> = tx.query_row(
            "SELECT generation,basis,summary,row_count FROM priority_gap_head WHERE singleton=1",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional()?;
        let usable = head.filter(|(_, prepared_basis, _, _)| {
            serde_json::from_str::<Value>(prepared_basis).is_ok_and(|stored| {
                stored["forecast_input"] == super::FORECAST_INPUT_VERSION
                    && stored["archive_input"] == ARCHIVE_INPUT_VERSION
            })
        });
        let Some((generation, prepared_basis, summary, total)) = usable else {
            return Ok(json!({"status":if running {"preparing"} else {"unavailable"},
                "dataset":current.dataset,"input_version":input_version,"refreshing":running,
                "nightly":nightly,"exclusion_revision":current.exclusions,"disclosure_basis":disclosure_basis}));
        };
        if page.generation.as_ref().is_some_and(|requested| requested != &generation) {
            return Ok(json!({"status":"changed","dataset":current.dataset}));
        }
        let check = || { ensure!(!stopped(), optional_read::Unavailable); Ok(()) };
        let mut query = tx.prepare("SELECT payload FROM priority_gap_row WHERE generation=?1 AND ordinal>=?2 ORDER BY ordinal LIMIT 30")?;
        let mut rows = query.query((&generation, page.offset))?;
        let mut gaps = Vec::new();
        while let Some(row) = rows.next()? {
            let gap: RankedGap = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            if row_withheld(&gap, &protected, &check)? {
                gaps.push(json!({"withheld":true}));
                continue;
            }
            gaps.push(gap.public());
        }
        let report: Value = serde_json::from_str(&summary)?;
        let mut summary: Vec<Value> = serde_json::from_value(report["sides"].clone())?;
        ensure!(summary.len() <= 2, optional_read::Unavailable);
        // Reports are side-wide aggregates. Hide them during an active blind
        // exercise, since even simple totals could reveal its saved path.
        if !protected.is_empty() {
            for side in &mut summary {
                side["maia"] = Value::Null;
                side["games"] = Value::Null;
            }
        }
        let prepared: Value = serde_json::from_str(&prepared_basis)?;
        Ok(json!({"status":"ready","dataset":current.dataset,"generation":generation,
            "disclosure_basis":disclosure_basis,
            "input_version":input_version,"refreshing":running,"stale":prepared_basis != encoded_basis,
            "summary":summary,"total":total,"gaps":gaps,"prepared_day":prepared["day"],"prepared_at":report["prepared_at"],
            "nightly":nightly,"exclusion_revision":current.exclusions, "summary_withheld":!protected.is_empty()}))
    }).await.map(crate::json_view::json_view).map_err(ApiError)
}

type Score = (f64, Option<u64>, Option<f64>);

fn compare(a: Score, b: Score) -> std::cmp::Ordering {
    a.0.total_cmp(&b.0)
        .then(a.1.cmp(&b.1))
        .then(a.2.unwrap_or(-1.0).total_cmp(&b.2.unwrap_or(-1.0)))
}

fn score(
    maia: Option<f64>,
    games: Option<u64>,
    count: Option<u64>,
    weighted: f64,
    exposure: f64,
) -> f64 {
    if weighted > 0. {
        // One game of prior evidence, omitted when Maia is unavailable.
        return match maia {
            Some(p) => (weighted + p) / (exposure + 1.),
            None => weighted / exposure,
        };
    }
    // Preserve the previous cross-color ordering for the remaining gaps.
    match (games, count, maia) {
        (Some(n), Some(k), Some(p)) => {
            (k as f64 + FALLBACK_PRIOR * p) / (n as f64 + FALLBACK_PRIOR)
        }
        (Some(n), Some(k), None) if n > 0 => k as f64 / n as f64,
        _ => maia.unwrap_or_default(),
    }
}

fn compare_rows(a: &RankedGap, b: &RankedGap) -> std::cmp::Ordering {
    b.opponent_first.cmp(&a.opponent_first).then_with(|| {
        compare(
            (b.score, b.encounters, b.maia),
            (a.score, a.encounters, a.maia),
        )
        .then_with(|| a.position.cmp(&b.position))
        .then_with(|| a.color.cmp(&b.color))
    })
}

#[cfg(test)]
#[path = "priority_deadline_tests.rs"]
mod deadline_tests;

#[cfg(test)]
mod tests;
