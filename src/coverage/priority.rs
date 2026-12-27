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

pub(crate) async fn refresh(path: PathBuf, writer: writer::Writer, dataset: String) -> ApiResult {
    let deadline = Instant::now() + WORK_LIMIT;
    let actual = optional_read::read_value(
        optional_read::Reader::CoverageGaps,
        path.clone(),
        |db, _| db::dataset(db),
    )
    .await
    .map_err(ApiError)?;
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
mod tests {
    use super::*;

    #[test]
    fn a_combined_address_loses_authority_when_another_repertoire_fills_the_gap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::init(&dir.path().join("obsolete-gap.sqlite3"))?;
        let save = |label: &str, pgn: &str, destination: Option<&str>| -> Result<String> {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: label.into(),
                    color: "white".into(),
                    route: chess::parse_gap_pgn(pgn)?.main,
                    start_at: 0,
                },
                destination,
            )
        };
        let first = save("Italian", "1. e4 e5 2. Nf3", None)?;
        let second = save("Queen pawn", "1. d4 d5 2. c4", None)?;
        let lead_in = chess::parse_gap_pgn("1. e4 c5")?.main;
        let position = chess::position_id(&chess::board_at(&lead_in, 2)?);
        let mut row = RankedGap::combined(GapEvidence {
            position,
            color: "white".into(),
            maia: Some(0.12),
            encounters: None,
            weighted: 0.,
            exposure: 0.,
            last_played: None,
            games: None,
            forecast_incomplete: false,
            proof: Some(BTreeSet::new()),
            route: lead_in,
            destination: None,
            destinations: Vec::new(),
            variant_witnesses: Vec::new(),
        });
        row.authority = Some(AuthoringBasis::capture(&db)?);
        db.execute("INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES('snapshot',1,1)", [])?;
        db.execute(
            "INSERT INTO priority_gap_row VALUES('snapshot',0,?1)",
            [serde_json::to_string(&row)?],
        )?;
        assert!(selected(&db, "snapshot", 0, &second, &|| false).is_ok());
        let before_c5 = chess::parse_gap_pgn("1. e4")?.main;
        db.execute(
            "INSERT INTO coverage_exclusion VALUES('white',?1,'c7c5',?2,?3,1,1)",
            (
                chess::position_id(&chess::board_at(&before_c5, 1)?),
                &first,
                serde_json::to_string(&before_c5)?,
            ),
        )?;
        let mut legacy = serde_json::to_value(&row)?;
        legacy["authority"] = serde_json::to_value(AuthoringBasis::capture(&db)?)?;
        legacy.as_object_mut().unwrap().remove("archive_input");
        db.execute(
            "UPDATE priority_gap_row SET payload=?1 WHERE generation='snapshot'",
            [legacy.to_string()],
        )?;
        assert!(
            selected(&db, "snapshot", 0, &second, &|| false)
                .is_err_and(|e| e.is::<catalog::Stale>())
        );
        db.execute(
            "UPDATE priority_gap_row SET payload=?1 WHERE generation='snapshot'",
            [serde_json::to_string(&row)?],
        )?;
        db.execute(
            "UPDATE coverage_exclusion_revision SET revision=revision+1",
            [],
        )?;
        assert!(
            selected(&db, "snapshot", 0, &second, &|| false)
                .is_err_and(|e| e.is::<catalog::Stale>())
        );
        db.execute("DELETE FROM coverage_exclusion WHERE target=?1", [&first])?;
        let unrelated = catalog::OpeningInput {
            name: "Other color".into(),
            color: "black".into(),
            start_at: 1,
            route: chess::parse_gap_pgn("1. c4 e5")?.main,
        };
        catalog::save_opening(&db, &unrelated, None)?;
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('queen-variant',?1,'white','Queen variant')", [&second])?;
        crate::opening_variants::insert_line(
            &db,
            "queen-variant",
            &crate::opening_variants::Line {
                route: chess::parse_gap_pgn("1. d4 d5 2. Nf3")?.main,
                start_at: 2,
                replaces: true,
            },
        )?;
        // This old ranking row is usable after an unrelated edit, even with
        // neither report preparation nor archive/model evidence available.
        db.authorizer(Some(
            |context: rusqlite::hooks::AuthContext<'_>| match context.action {
                rusqlite::hooks::AuthAction::Read {
                    table_name,
                    column_name,
                    ..
                } if matches!(
                    table_name,
                    "games" | "coverage_report" | "priority_gap_head"
                ) || (table_name == "opening_variant_line" && column_name == "route") =>
                {
                    rusqlite::hooks::Authorization::Deny
                }
                _ => rusqlite::hooks::Authorization::Allow,
            },
        ));
        assert!(selected(&db, "snapshot", 0, &second, &|| false).is_ok());
        db.authorizer(
            None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
        );
        let continuation = catalog::OpeningInput {
            name: "Against the Sicilian".into(),
            color: "white".into(),
            start_at: 2,
            route: chess::parse_gap_pgn("1. e4 c5 2. Nf3")?.main,
        };
        catalog::save_opening(&db, &continuation, Some(&first))?;
        assert!(
            matches!(selected(&db, "snapshot", 0, &second, &|| false), Err(error) if error.is::<catalog::Stale>())
        );
        Ok(())
    }

    #[tokio::test]
    async fn retired_priority_generation_rejects_fresh_use_and_replays_an_accepted_save()
    -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("retained-horizon.sqlite");
        let db = Database::init(&path)?;
        let fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
        let root = Route {
            fen: fen.into(),
            moves: vec!["e2e4".into()],
        };
        let repertoire = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "White from ten".into(),
                color: "white".into(),
                start_at: 0,
                route: root.clone(),
            },
            None,
        )?;
        let mut lead_in = root;
        lead_in.moves.push("c7c5".into());
        let position = chess::position_id(&chess::board_at(&lead_in, 2)?);
        let row = json!({"position":position,"color":"white","score":1.0,"maia":null,"encounters":1,
            "reached_anchor":1,"distinct_games":1,"provisional":true,"proof":[]});
        db.execute("INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES('retained',1,1)", [])?;
        db.execute(
            "INSERT INTO priority_gap_row VALUES('retained',0,?1)",
            [serde_json::to_string(&row)?],
        )?;
        let dataset = db::dataset(&db)?;
        let draft = json!({"report":"retained","gap":0,"priority_repertoire":repertoire,
            "pgn":format!("[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. e4 c5 2. Nf3 *")});
        let command = chess::id(&[
            "gap-save-v1",
            &serde_json::to_string(&serde_json::from_value::<crate::gap_edit::Draft>(
                draft.clone(),
            )?)?,
        ]);
        let receipt = json!({"command":command,"lines":["accepted line"]});
        crate::opening_replacement::record_receipt(&db, &command, &receipt)?;
        let writer = writer::Writer::start(Database::open(&path)?, None)?;
        let mut fresh = Vec::new();
        fresh.push(matches!(inspect(path.clone(), Address {
            dataset: dataset.clone(), generation: "retained".into(), ordinal: 0,
        }, |_| Ok(vec![])).await, Err(error) if error.0.is::<catalog::Stale>()));
        let (stop, _) = tokio::sync::watch::channel(false);
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        fresh.push(
            matches!(crate::gap_edit::preview(path.clone(), slots.clone(), stop,
            serde_json::from_value(draft.clone())?, |_| Ok(vec![])).await,
            Err(error) if error.0.is::<catalog::Stale>()),
        );
        let replay = crate::gap_edit::save(
            path,
            writer,
            slots,
            serde_json::from_value(json!({"dataset":dataset,"command":command,"draft":draft}))?,
            |_| Ok(vec![]),
        )
        .await
        .map_err(|error| error.0)?;
        assert_eq!(replay.0, receipt);
        assert_eq!(
            fresh,
            [true, true],
            "retained inspect and preview must each be stale"
        );
        Ok(())
    }

    fn stage_gap(db: &Connection, generation: &str, route: &Route) -> Result<()> {
        let forecast = json!({
            "model":super::super::CURRENT_MODEL,
            "sides":{
                "white":{"totals":{"covered":0.,"open":1.,"outside":0.,"ended":0.,"unresolved":0.},
                    "gaps":[{"moves":route.moves,"probability":1.}]},
                "black":{"totals":{"covered":0.,"open":0.,"outside":0.,"ended":1.,"unresolved":0.},"gaps":[]}
            }
        });
        let model = combined::ModelReport::decode(&serde_json::to_vec(&forecast)?)?;
        let (mut gaps, _) = combined::projection(
            combined::capture(db, &|| false)?,
            Some(model),
            None,
            &|| false,
        )?;
        assert_eq!(gaps.len(), 1);
        let mut row = RankedGap::combined(gaps.remove(0));
        row.authority = Some(AuthoringBasis::capture(db)?);
        db.execute(
            "INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES(?1,1,1)",
            [generation],
        )?;
        db.execute(
            "INSERT INTO priority_gap_row VALUES(?1,0,?2)",
            (generation, serde_json::to_string(&row)?),
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn retained_gap_accepts_another_variant_after_scoped_exclusion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("variant-gap.sqlite3");
        let db = Database::init(&path)?;
        let base = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Queen pawn".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. d4 d5 2. c4")?.main,
                start_at: 0,
            },
            None,
        )?;
        let before = chess::parse_gap_pgn("1. e4")?.main;
        let after = chess::parse_gap_pgn("1. e4 c5")?.main;
        for id in ["a", "b"] {
            db.execute(
                "INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white',?1)",
                (id, &base),
            )?;
            crate::opening_variants::insert_line(
                &db,
                id,
                &crate::opening_variants::Line {
                    route: before.clone(),
                    start_at: 0,
                    replaces: true,
                },
            )?;
        }
        let mark = |target: &str| -> Result<()> {
            db.execute(
                "INSERT INTO coverage_exclusion VALUES('white',?1,'c7c5',?2,?3,1,1)",
                (
                    chess::position_id(&chess::board_at(&before, 1)?),
                    target,
                    serde_json::to_string(&before)?,
                ),
            )?;
            db.execute(
                "UPDATE coverage_exclusion_revision SET revision=revision+1",
                [],
            )?;
            Ok(())
        };
        let dataset = db::dataset(&db)?;
        let inspect_status = |generation: &'static str| {
            let address = Address {
                dataset: dataset.clone(),
                generation: generation.into(),
                ordinal: 0,
            };
            let path = path.clone();
            async move {
                let response = inspect(path, address, |_| Ok(vec![]))
                    .await
                    .map_err(|error| error.0)?;
                let body: Value = serde_json::from_slice(
                    &axum::body::to_bytes(response.into_body(), 128 * 1024).await?,
                )?;
                Ok::<_, anyhow::Error>(body["status"].clone())
            }
        };
        stage_gap(&db, "before", &after)?;
        mark("a")?;
        stage_gap(&db, "after", &after)?;
        catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Other color".into(),
                color: "black".into(),
                route: chess::parse_gap_pgn("1. c4 e5")?.main,
                start_at: 1,
            },
            None,
        )?;
        for generation in ["before", "after"] {
            assert_eq!(inspect_status(generation).await?, "ready");
            selected(&db, generation, 0, "b", &|| false)?;
            assert!(
                selected(&db, generation, 0, "a", &|| false)
                    .is_err_and(|e| e.is::<catalog::Stale>())
            );
        }
        mark("b")?;
        for generation in ["before", "after"] {
            assert_eq!(inspect_status(generation).await?, "stale");
            assert!(
                selected(&db, generation, 0, &base, &|| false)
                    .is_err_and(|e| e.is::<catalog::Stale>())
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn priority_save_settles_changed_destinations_and_recovers_exact_receipts() -> Result<()>
    {
        let fixture = [
            ("accepted", "e5", "Nc6"),
            ("marked", "c5", "d6"),
            ("deleted", "e6", "d5"),
        ];
        let mut failures = Vec::new();
        for linked in [false, true] {
            let folder = tempfile::tempdir()?;
            let path = folder.path().join("priority-save.sqlite");
            let db = Database::init(&path)?;
            let mut base = None;
            for (_, first, second) in fixture {
                let input = catalog::OpeningInput {
                    name: "White repertoire".into(),
                    color: "white".into(),
                    start_at: 0,
                    route: chess::parse_gap_pgn(&format!("1. e4 {first} 2. Nf3 {second}"))?.main,
                };
                let line = catalog::save_opening(&db, &input, base.as_deref())?;
                base.get_or_insert(line);
            }
            let base = base.unwrap();
            let variant = "local-white";
            let (target, preview_endpoint, save_endpoint, second_move) = if linked {
                db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES(?1,?2,'white','Local White')", (variant, &base))?;
                for (_, first, second) in fixture {
                    crate::opening_variants::insert_line(
                        &db,
                        variant,
                        &crate::opening_variants::Line {
                            route: chess::parse_gap_pgn(&format!("1. e4 {first} 2. Nc3 {second}"))?
                                .main,
                            start_at: 2,
                            replaces: true,
                        },
                    )?;
                }
                (variant, "variants/preview", "variants/save", "Nc3")
            } else {
                (base.as_str(), "preview", "save", "Nf3")
            };
            let dataset = db::dataset(&db)?;
            let writer = writer::Writer::start(Database::open(&path)?, None)?;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            let app = std::sync::Arc::new(crate::Runtime::new(path, writer.clone(), None));
            let server = tokio::spawn(
                axum::serve(listener, crate::router(folder.path(), port, app)).into_future(),
            );
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()?;
            let post = |endpoint: &str, body: Value| {
                client
                    .post(format!("http://127.0.0.1:{port}/api/coverage/{endpoint}"))
                    .json(&body)
                    .send()
            };
            let run = async {
                let mut accepted = None;
                for (ordinal, (generation, first, second)) in fixture.into_iter().enumerate() {
                    let lead = format!("1. e4 {first} 2. {second_move} {second}");
                    let route = chess::parse_gap_pgn(&lead)?.main;
                    stage_gap(&db, generation, &route)?;
                    let pgn = if ordinal == 0 {
                        format!("{lead} 3. g3 h6 (3... Nf6 4. Bg2) 4. Bg2")
                    } else { format!("{lead} 3. g3") };
                    let mut followups = Vec::new();
                    if ordinal == 0 {
                        for (index, reply) in ["h6", "Nf6"].into_iter().enumerate() {
                            let followup = chess::parse_gap_pgn(&format!("{lead} 3. g3 {reply}"))?.main;
                            let position = chess::position_id(&chess::board_at(&followup, followup.moves.len())?);
                            let mut row = published_gap(&db, generation, 0)?;
                            row.position = position.clone();
                            row.route = Some(followup);
                            db.execute("INSERT INTO priority_gap_row VALUES(?1,?2,?3)",
                                (generation, index + 1, serde_json::to_string(&row)?))?;
                            followups.push(position);
                        }
                        db.execute("UPDATE priority_gap_stage SET next_ordinal=3 WHERE generation=?1", [generation])?;
                    }
                    let inspect_address = |index: usize| client.get(format!("http://127.0.0.1:{port}/api/coverage/priority/gap"))
                        .query(&[("dataset", dataset.clone()), ("generation", generation.to_owned()), ("ordinal", index.to_string())])
                        .send();
                    for index in 1..=followups.len() {
                        let result: Value = inspect_address(index).await?.error_for_status()?.json().await?;
                        assert_eq!(result["status"], "ready");
                    }
                    let draft = if linked {
                        json!({"address":{"kind":"priority","report":generation,"gap":0,"variant":target},"pgn":pgn})
                    } else {
                        json!({"report":generation,"gap":0,"pgn":pgn,"priority_repertoire":target})
                    };
                    let mut preview_input = draft.clone();
                    if linked {
                        preview_input["dataset"] = json!(dataset);
                    }
                    let preview: Value = post(preview_endpoint, preview_input).await?.error_for_status()?.json().await?;
                    if linked {
                        assert_eq!(preview["destination"], "variant");
                    } else {
                        assert_eq!(preview["new_replies"], if ordinal == 0 { 3 } else { 1 });
                    }
                    let save = json!({"dataset":dataset,"command":preview["command"],"draft":draft});
                    if ordinal == 0 {
                        let receipt: Value = post(save_endpoint, save.clone()).await?.error_for_status()?.json().await?;
                        assert_eq!(receipt["command"], save["command"]);
                        for (index, position) in followups.iter().enumerate() {
                            if linked {
                                assert!(crate::opening_variants::has_local_coverage_address(&db, variant, position)?);
                            } else {
                                let reply = catalog::current_opening_reply(&db, &base, position)?.unwrap();
                                assert_eq!(serde_json::from_str::<Value>(&reply.answers)?, json!(["f1g2"]));
                            }
                            let result: Value = inspect_address(index + 1).await?.error_for_status()?.json().await?;
                            assert_eq!(result["status"], "stale");
                            assert_eq!(result["position"], *position);
                            assert_eq!(result["ordinal"], index + 1);
                            assert!(result.get("route").is_none());
                        }
                        accepted = Some((save.clone(), receipt));
                    }
                    if ordinal <= 1 {
                        post("exclusions", json!({
                            "dataset":dataset,
                            "command":format!("12345678-1234-4234-8234-{ordinal:012}"),
                            "revision":ordinal,
                            "excluded":true,
                            "color":"white",
                            "route":route,
                            "movement":"g2g3",
                            "target":target,
                        })).await?.error_for_status()?;
                    }
                    if ordinal == 0 {
                        continue;
                    }
                    if ordinal == 2 {
                        let deleted = base.clone();
                        writer.foreground(move |db| {
                            ensure!(db.execute("DELETE FROM repertoire_choices WHERE repertoire_id=?1 AND color='white'", [deleted])? == 1);
                            Ok(())
                        }).await?;
                    }
                    let failed = post(save_endpoint, save.clone()).await?;
                    let status = failed.status();
                    let body: Value = failed.json().await?;
                    let expected = if ordinal == 1 {
                        "Restore this move to coverage before saving it here."
                    } else {
                        "This destination is no longer available. Choose another repertoire."
                    };
                    if status != reqwest::StatusCode::CONFLICT
                        || body["code"] != "stale_gap"
                        || body["error"] != expected
                    {
                        failures.push((linked, generation, status, body));
                    }
                    assert!(crate::opening_replacement::receipt(&db, save["command"].as_str().unwrap())?.is_none());
                    let (original, receipt) = accepted.as_ref().unwrap();
                    let replay: Value = post(save_endpoint, original.clone()).await?.error_for_status()?.json().await?;
                    assert_eq!(&replay, receipt);
                }
                assert_eq!(db.query_row("SELECT count(*) FROM gap_save_receipt", [], |row| row.get::<_, usize>(0))?, 1);
                Ok::<_, anyhow::Error>(())
            }.await;
            server.abort();
            run?;
        }
        assert!(
            failures.is_empty(),
            "Unexpected save response: {failures:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn ranked_list_and_inspection_withhold_evidence_from_any_contributing_route() -> Result<()>
    {
        fn first_owner_protected(_: &Connection) -> Result<Vec<String>> {
            Ok(vec![position_after("1. Nf3 d5")?])
        }
        fn secondary_scope_protected(_: &Connection) -> Result<Vec<String>> {
            Ok(vec![position_after("1. d4 d5")?])
        }
        fn unprotected(_: &Connection) -> Result<Vec<String>> {
            Ok(vec![])
        }
        fn position_after(pgn: &str) -> Result<String> {
            let route = chess::parse_gap_pgn(pgn)?.main;
            Ok(chess::position_id(&chess::board_at(
                &route,
                route.moves.len(),
            )?))
        }
        async fn body(response: ViewResult) -> Result<Value> {
            let response = response.map_err(|error| error.0)?;
            Ok(serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 128 * 1024).await?,
            )?)
        }

        let folder = tempfile::tempdir()?;
        let path = folder.path().join("disclosure.sqlite");
        let db = Database::init(&path)?;
        let captured = basis(&db)?;
        let save_opening = |name, pgn| -> Result<String> {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: String::from(name),
                    color: "white".into(),
                    start_at: 0,
                    route: chess::parse_gap_pgn(pgn)?.main,
                },
                None,
            )
        };
        save_opening("Knight opening", "1. Nf3 d5 2. d4")?;
        save_opening("Queen's pawn", "1. d4 Nf6 2. Nf3")?;
        save_opening("Sicilian", "1. e4 c5 2. Nc3")?;
        let route_a = chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6")?.main;
        let route_b = chess::parse_gap_pgn("1. d4 Nf6 2. Nf3 d5")?.main;
        let route_c = chess::parse_gap_pgn("1. d4 d5 2. Nf3 Nf6")?.main;
        let position = position_after("1. Nf3 d5 2. d4 Nf6")?;
        let other = chess::parse_gap_pgn("1. e4 c5")?.main;
        let mut rows = [
            RankedGap::combined(GapEvidence {
                position,
                color: "white".into(),
                maia: Some(0.9),
                encounters: Some(3),
                weighted: 3.,
                exposure: 4.,
                last_played: Some("2026-12-10".parse()?),
                games: Some(4),
                forecast_incomplete: false,
                proof: Some(BTreeSet::from([
                    chess::position_id(&chess::board_at(&route_a, 2)?),
                    chess::position_id(&chess::board_at(&route_c, 2)?),
                ])),
                route: route_b,
                destination: None,
                destinations: vec![0, 1],
                variant_witnesses: Vec::new(),
            }),
            RankedGap::combined(GapEvidence {
                position: position_after("1. e4 c5")?,
                color: "white".into(),
                maia: Some(0.2),
                encounters: Some(1),
                weighted: 1.,
                exposure: 4.,
                last_played: Some("2026-12-10".parse()?),
                games: Some(4),
                forecast_incomplete: false,
                proof: Some(BTreeSet::new()),
                route: other,
                destination: None,
                destinations: vec![2],
                variant_witnesses: Vec::new(),
            }),
        ];
        assert!((rows[0].score - (3. + 0.9) / 5.).abs() < 1e-8);
        assert_eq!(score(None, Some(4), Some(1), 0.5, 2.5), 0.2);
        let mut fallback = serde_json::from_value::<RankedGap>(serde_json::to_value(&rows[0])?)?;
        fallback.opponent_first = false;
        fallback.last_played = None;
        fallback.encounters = Some(0);
        fallback.score = score(Some(0.9), Some(4), Some(0), 0., 2.5);
        assert_eq!(fallback.score, 20. * 0.9 / 24.);
        assert!(fallback.score > rows[1].score);
        assert!(compare_rows(&rows[1], &fallback).is_lt());
        assert!(compare_rows(&rows[0], &rows[1]).is_lt());
        for row in &mut rows {
            row.authority = Some(AuthoringBasis::capture(&db)?);
        }
        db.execute("INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES('snapshot',?1,1)", [rows.len()])?;
        db.execute(
            "INSERT INTO priority_gap_head VALUES(1,'snapshot',?1,?2,?3)",
            (
                serde_json::to_string(&captured)?,
                r#"{"sides":[]}"#,
                rows.len(),
            ),
        )?;
        for (ordinal, row) in rows.iter().enumerate() {
            db.execute(
                "INSERT INTO priority_gap_row VALUES('snapshot',?1,?2)",
                (ordinal, serde_json::to_string(row)?),
            )?;
        }
        let page = |offset| Page {
            dataset: captured.dataset.clone(),
            generation: Some("snapshot".into()),
            offset,
        };
        let address = || Address {
            dataset: captured.dataset.clone(),
            generation: "snapshot".into(),
            ordinal: 0,
        };
        let open = body(list(path.clone(), page(0), unprotected).await).await?;
        assert_eq!(open["gaps"][0]["destinations"], json!([0, 1]));
        assert_eq!(open["gaps"][0]["distinct_games"], 3);
        assert_eq!(open["gaps"][0]["last_played"], "2026-12-10");
        let inspected = body(inspect(path.clone(), address(), unprotected).await).await?;
        assert_eq!(inspected["position"], rows[0].position);
        for withheld in [
            first_owner_protected as super::super::WithheldPositions,
            secondary_scope_protected,
        ] {
            let private = body(list(path.clone(), page(0), withheld).await).await?;
            assert_eq!(private["gaps"][0], json!({"withheld":true}));
            assert_eq!(private["gaps"][1], open["gaps"][1]);
            let paged = body(list(path.clone(), page(1), withheld).await).await?;
            assert_eq!(paged["gaps"], json!([open["gaps"][1]]));
            assert_eq!(
                body(inspect(path.clone(), address(), withheld).await).await?,
                json!({"status":"withheld"})
            );
        }

        // A row whose contributing paths exceeded the proof budget is
        // withheld anywhere Study is protecting an answer.
        rows[1].proof = None;
        db.execute(
            "UPDATE priority_gap_row SET payload=?1 WHERE generation='snapshot' AND ordinal=1",
            [serde_json::to_string(&rows[1])?],
        )?;
        let private = body(list(path.clone(), page(1), first_owner_protected).await).await?;
        assert_eq!(private["gaps"], json!([{"withheld":true}]));
        let inspect_address = Address {
            ordinal: 1,
            ..address()
        };
        assert_eq!(
            body(inspect(path, inspect_address, first_owner_protected).await).await?,
            json!({"status":"withheld"})
        );
        Ok(())
    }
}
