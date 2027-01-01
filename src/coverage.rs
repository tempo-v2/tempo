use crate::http_result::{ApiError, ApiResult, ViewResult};
use crate::{db::Database, catalog, chess, optional_read};
use anyhow::{Context, Result, ensure};
use axum::Json;
#[cfg(test)]
use axum::extract::{Path, State};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::Semaphore;

#[derive(Serialize, Deserialize, Clone)]
pub struct Scan {
    pub repertoire: String,
    pub color: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    // An admission fence for browser scans. The report ID binds the actual
    // dataset, and the forecast worker does not consume this request field.
    #[serde(default, skip_serializing)]
    dataset: Option<String>,
    pub(crate) route: chess::Route,
    through: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Gap {
    pub fen: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) variant_owned: bool,
    moves: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    alternate_routes: Vec<Vec<String>>,
    probability: f64,
}

#[derive(Serialize)]
struct GapView<'a> {
    fen: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    variant_owned: bool,
    moves: &'a [String],
    probability: f64,
}

impl Gap {
    fn routes(&self) -> impl Iterator<Item = &Vec<String>> + Clone {
        std::iter::once(&self.moves).chain(&self.alternate_routes)
    }
}

#[derive(Serialize, Deserialize)]
pub struct Forecast {
    #[serde(default)]
    model: ForecastModel,
    gaps: Vec<Gap>,
    pub reach: HashMap<String, f64>,
    paths: Vec<(Vec<String>, f64)>,
    ended: f64,
    conflict: f64,
    unresolved: f64,
}

const STARTING_FEN: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
const PRIORITY_HORIZON: u32 = 10;

const CURRENT_MODEL: &str = "maia3-5m-1500-history-v1";
const FORECAST_INPUT_VERSION: &str = "published-replies-and-witnesses-v2";

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum ForecastModel {
    #[default]
    Maia2,
    #[serde(rename = "maia3-5m-1500-history-v1")]
    Maia3,
}

impl ForecastModel {
    fn is_current(self) -> bool {
        self == Self::Maia3
    }

    fn label(self) -> &'static str {
        match self {
            Self::Maia2 => "Maia-2 Rapid 1500/1500",
            Self::Maia3 => "Maia-3 5M 1500/1500",
        }
    }
}

#[derive(Debug)]
pub struct SupersededModel;
impl std::fmt::Display for SupersededModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "This report used an older Maia model. Rescan before applying the opening order.",
        )
    }
}
impl std::error::Error for SupersededModel {}

const PAGE_SIZE: usize = 30;
const MAX_NODES: usize = 3000;
const MAX_PATH: usize = 100;

struct Projection {
    model: String,
    header: String,
    studied: String,
    pages: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct StudyInput {
    cards: Vec<String>,
    paths: Vec<(Vec<usize>, f64)>,
}

impl Projection {
    fn prepare(forecast: &Forecast) -> Result<Self> {
        let mut routes = forecast.gaps.iter().flat_map(Gap::routes);
        ensure!(
            routes.clone().count() <= MAX_NODES && forecast.paths.len() <= MAX_NODES,
            "Coverage forecast exceeds its node budget"
        );
        ensure!(
            routes.all(|moves| moves.len() <= 2 * MAX_PATH),
            "Coverage gap route exceeds its move budget"
        );
        let mut ids = HashMap::new();
        let mut cards = Vec::new();
        let mut paths = Vec::new();
        let mut authored = 0.0;
        for (path, mass) in &forecast.paths {
            ensure!(
                path.len() <= MAX_PATH,
                "Coverage path exceeds its move budget"
            );
            authored += mass;
            let path = path
                .iter()
                .map(|card| {
                    *ids.entry(card).or_insert_with(|| {
                        let index = cards.len();
                        cards.push(card.to_owned());
                        index
                    })
                })
                .collect();
            paths.push((path, *mass));
        }
        ensure!(
            cards.len() <= MAX_NODES,
            "Coverage forecast exceeds its card budget"
        );
        let studied = serde_json::to_string(&StudyInput { cards, paths })?;
        ensure!(
            studied.len() <= 2 * 1024 * 1024,
            "Coverage summary exceeds its byte budget"
        );
        let header = serde_json::to_string(&json!({
            "authored": authored, "ended": forecast.ended, "conflict": forecast.conflict,
            "unresolved": forecast.unresolved, "total": forecast.gaps.len()
        }))?;
        let pages = forecast
            .gaps
            .chunks(PAGE_SIZE)
            .map(|page| {
                let encoded = serde_json::to_string(page)?;
                ensure!(
                    encoded.len() <= 256 * 1024,
                    "Coverage page exceeds its byte budget"
                );
                Ok(encoded)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            model: serde_json::to_string(&forecast.model)?,
            header,
            studied,
            pages,
        })
    }

    fn insert(&self, db: &Connection, id: &str) -> Result<()> {
        db.execute(
            "INSERT INTO coverage_view VALUES(?1,?2,?3,?4)",
            (
                id,
                &self.header,
                &self.studied,
                &self.model,
            ),
        )?;
        let mut insert = db.prepare_cached("INSERT INTO coverage_gap_page VALUES(?1,?2,?3)")?;
        for (page, gaps) in self.pages.iter().enumerate() {
            insert.execute((id, page, gaps))?;
        }
        Ok(())
    }
}

pub fn backfill_views(db: &Connection) -> Result<()> {
    let mut query = db.prepare("SELECT id,report FROM coverage_report")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let forecast = serde_json::from_str(&row.get::<_, String>(1)?)?;
        Projection::prepare(&forecast)?.insert(db, &id)?;
    }
    Ok(())
}

// Application supplies the withheld position facts from the same read snapshot.
pub(crate) type WithheldPositions = fn(&Connection) -> Result<Vec<String>>;

pub(crate) mod priority;
pub(crate) mod exclusion;
mod combined;
mod scan;
pub use catalog::authored_reply_revision as revision;
pub(crate) use scan::{ScanAdmission, ScanFailure, start};
#[cfg(test)]
pub(crate) use scan::{ProcessFixture, hold_shutdown_reaper};

// Only the admitted scan, readiness probe and Priority Gaps jobs dispatch a physical
// phase. Each job runs one such thread at a time, independent of Tokio's
// shared blocking queue. A dropped waiter cannot release an active phase.
type PhasePermit = std::sync::Arc<tokio::sync::SemaphorePermit<'static>>;

pub(crate) fn spawn_phase<T: Send + 'static>(
    name: &'static str,
    permit: PhasePermit,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<impl Future<Output = Result<T>>> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let physical = permit.clone();
    let worker = std::thread::Builder::new().name(name.into()).spawn(move || {
        let _physical = physical;
        let _ = send.send(work());
    })?;
    Ok(async move {
        let _permit = permit;
        let outcome = receive.await;
        worker.join().map_err(|_| anyhow::anyhow!("{name} panicked"))?;
        Ok(outcome?)
    })
}

#[derive(Default, Deserialize)]
pub struct Page {
    #[serde(default)]
    offset: usize,
}
fn scan_metadata(db: &Connection, id: &str) -> Result<(Scan, i64)> {
    let (request, rev): (String, i64) = db
        .query_row(
            "SELECT request,revision FROM coverage_report WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .context("Run the coverage scan again.")?;
    Ok((serde_json::from_str(&request)?, rev))
}

fn base_report_id(dataset: &str, revision: i64, scan: &Scan) -> Result<String> {
    Ok(chess::id(&[
        FORECAST_INPUT_VERSION,
        CURRENT_MODEL,
        dataset,
        &revision.to_string(),
        &serde_json::to_string(scan)?,
    ]))
}

fn predecessor_report_id(dataset: &str, revision: i64, scan: &Scan) -> Result<String> {
    Ok(chess::id(&[
        CURRENT_MODEL,
        dataset,
        &revision.to_string(),
        &serde_json::to_string(scan)?,
    ]))
}

fn variant_report_id(base: &str, basis: &crate::opening_variants::Basis) -> Result<String> {
    Ok(chess::id(&["variant-coverage-v2", base, &serde_json::to_string(basis)?]))
}

fn base_report_proves_dataset(dataset: &str, id: &str, scan: &Scan, rev: i64) -> Result<bool> {
    Ok(scan.variant.is_none()
        && (base_report_id(dataset, rev, scan)? == id
            || predecessor_report_id(dataset, rev, scan)? == id))
}

pub(crate) fn check_command_dataset(
    db: &Connection,
    expected: Option<&str>,
    report: &str,
) -> Result<String> {
    let dataset = crate::db::dataset(db)?;
    if let Some(expected) = expected {
        ensure!(dataset == expected, crate::db::DatasetMismatch);
    } else {
        // Older browser journals did not carry a dataset. The original base
        // report identity attests its origin, including after a database copy.
        let (scan, revision) = scan_metadata(db, report).map_err(|_| crate::db::DatasetMismatch)?;
        ensure!(
            base_report_proves_dataset(&dataset, report, &scan, revision)?,
            crate::db::DatasetMismatch
        );
    }
    Ok(dataset)
}

pub(crate) fn fresh(db: &Connection, id: &str, scan: &Scan, rev: i64) -> Result<bool> {
    let dataset = crate::db::dataset(db)?;
    let predecessor = predecessor_report_id(&dataset, rev, scan)?;
    let Some(variant) = &scan.variant else {
        return Ok(id != predecessor && revision(db, &scan.repertoire)? == rev);
    };
    let recorded = recorded_variant_basis(db, id, variant, rev)?;
    if id == variant_report_id(&predecessor, &recorded)? {
        return Ok(false);
    }
    let current = crate::opening_variants::basis(db, &scan.repertoire, &scan.color, variant);
    match current {
        Ok(current) => {
            Ok(current == recorded)
        }
        Err(error) if error.is::<crate::catalog::MissingRepertoire>() => Ok(false),
        Err(error) => Err(error),
    }
}

fn recorded_variant_basis(
    db: &Connection,
    id: &str,
    variant: &str,
    rev: i64,
) -> Result<crate::opening_variants::Basis> {
    let expected: (i64, i64) = db.query_row(
        "SELECT base_lines,variant_revision FROM coverage_variant_report WHERE report=?1 AND variant=?2",
        (id, variant), |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(crate::opening_variants::Basis {
        replies: rev,
        lines: expected.0,
        variant: expected.1,
    })
}

fn report_proves_gap_routes(
    db: &Connection,
    dataset: &str,
    id: &str,
    scan: &Scan,
    rev: i64,
) -> Result<bool> {
    let base = base_report_id(dataset, rev, scan)?;
    match &scan.variant {
        Some(variant) => {
            Ok(id == variant_report_id(&base, &recorded_variant_basis(db, id, variant, rev)?)?)
        }
        None => Ok(id == base),
    }
}

fn gap_chunk(db: &Connection, id: &str, page: usize) -> Result<Vec<Gap>> {
    let encoded: Option<String> = db
        .query_row(
            "SELECT gaps FROM coverage_gap_page WHERE report_id=?1 AND page=?2",
            (id, page),
            |r| r.get(0),
        )
        .optional()?;
    Ok(encoded
        .map(|json| serde_json::from_str(&json))
        .transpose()?
        .unwrap_or_default())
}

fn page_view(
    db: &Connection,
    id: &str,
    offset: usize,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Value> {
    let (scan, rev) = scan_metadata(db, id)?;
    let (encoded, model): (String, String) = db.query_row(
        "SELECT header,model_id FROM coverage_view WHERE report_id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let model: ForecastModel = serde_json::from_str(&model)?;
    let mut header: Value = serde_json::from_str(&encoded)?;
    header["model"] = json!(model.label());
    header["model_superseded"] = json!(!model.is_current());
    let total = header["total"]
        .as_u64()
        .context("Missing coverage gap count")? as usize;
    let mut gaps = Vec::new();
    if offset < total {
        gaps.extend(
            gap_chunk(db, id, offset / PAGE_SIZE)?
                .into_iter()
                .skip(offset % PAGE_SIZE),
        );
        if gaps.len() < PAGE_SIZE && offset + gaps.len() < total {
            gaps.extend(
                gap_chunk(db, id, offset / PAGE_SIZE + 1)?
                    .into_iter()
                    .take(PAGE_SIZE - gaps.len()),
            );
        }
    }
    let dataset = crate::db::dataset(db)?;
    let disclosure_basis = crate::opening_disclosure::basis(withheld);
    let verified = base_report_proves_dataset(&dataset, id, &scan, rev)?;
    let check = || {
        ensure!(!stopped(), optional_read::Unavailable);
        Ok(())
    };
    if !withheld.is_empty() {
        let mut protected = !report_proves_gap_routes(db, &dataset, id, &scan, rev)?
            || chess::route_crosses_positions(&scan.route, withheld, &check)?;
        for suffix in gaps.iter().flat_map(Gap::routes) {
            if protected {
                break;
            }
            protected = chess::route_crosses_positions(&lead_in(&scan, suffix), withheld, &check)?;
        }
        if protected {
            // Retained pre-dataset commands use the report's origin proof, not its moves.
            let mut result = json!({
                "id": id, "dataset": dataset, "withheld": true, "disclosure_basis": disclosure_basis,
            });
            if verified {
                result["verified_dataset"] = json!(dataset);
            }
            return Ok(result);
        }
    }
    header["stale"] = json!(!fresh(db, id, &scan, rev)?);
    if let Some(variant) = &scan.variant {
        header["variant_name"] = json!(crate::opening_variants::name(db, variant)?);
    }
    if verified {
        header["verified_dataset"] = json!(dataset);
    }
    header["dataset"] = json!(dataset);
    header["disclosure_basis"] = json!(disclosure_basis);
    header["id"] = json!(id);
    header["scan"] = serde_json::to_value(scan)?;
    let views: Vec<_> = gaps.iter()
        .map(|gap| GapView {
            fen: &gap.fen,
            variant_owned: gap.variant_owned,
            moves: &gap.moves,
            probability: gap.probability,
        })
        .collect();
    header["gaps"] = serde_json::to_value(views)?;
    Ok(header)
}

fn studied_coverage(db: &Connection, id: &str) -> Result<f64> {
    let encoded: String = db.query_row(
        "SELECT studied_input FROM coverage_view WHERE report_id=?1",
        [id],
        |r| r.get(0),
    )?;
    let StudyInput { cards, paths } = serde_json::from_str(&encoded)?;
    let mut seen = vec![false; cards.len()];
    let mut query = db.prepare_cached(
        "SELECT j.key FROM json_each(?1) j CROSS JOIN learning l WHERE l.card_id=j.value",
    )?;
    let mut rows = query.query([serde_json::to_string(&cards)?])?;
    while let Some(row) = rows.next()? {
        seen[row.get::<_, usize>(0)?] = true;
    }
    Ok(paths
        .into_iter()
        .filter(|(path, _)| path.iter().all(|&card| seen[card]))
        .map(|(_, mass)| mass)
        .sum())
}

fn allow_gap_page_reads(db: &Connection) {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    db.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Read {
            table_name: "metadata",
            column_name: "dataset",
        }
        | AuthAction::Read {
            table_name: "coverage_report",
            column_name: "id" | "request" | "revision",
        }
        | AuthAction::Read {
            table_name: "coverage_view",
            column_name: "report_id" | "header" | "model_id",
        }
        | AuthAction::Read {
            table_name: "coverage_gap_page",
            column_name: "report_id" | "page" | "gaps",
        }
        | AuthAction::Read {
            table_name: "coverage_variant_report",
            column_name: "report" | "variant" | "base_lines" | "variant_revision",
        }
        | AuthAction::Read {
            table_name: "opening_variant",
            column_name: "id" | "base" | "color" | "name" | "revision",
        }
        | AuthAction::Read {
            table_name: "coverage_revision" | "opening_line_revision",
            column_name: "repertoire" | "revision",
        }
        | AuthAction::Read {
            table_name: "repertoire_choices",
            column_name: "repertoire_id" | "color",
        }
        | AuthAction::Function {
            function_name: "coalesce",
        }
        | AuthAction::Select
        | AuthAction::Transaction { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
}

pub async fn gaps(
    database: std::path::PathBuf,
    id: String,
    page: Page,
    withheld: WithheldPositions,
) -> ViewResult {
    crate::optional_read::read_until(optional_read::Reader::CoverageGaps, database, move |c, stopped| {
        let tx = c.transaction()?;
        let positions = withheld(&tx)?;
        // Only the independently composed disclosure capability may read Study facts.
        allow_gap_page_reads(&tx);
        page_view(&tx, &id, page.offset, &positions, stopped)
    })
    .await
    .map(crate::json_view::json_view)
    .map_err(crate::http_result::ApiError)
}

pub async fn studied(database: std::path::PathBuf, id: String) -> ViewResult {
    crate::optional_read::read(optional_read::Reader::CoverageStudied, database, move |c| {
        let tx = c.transaction()?;
        let variant = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM coverage_variant_report WHERE report=?1)",
            [&id],
            |row| row.get::<_, bool>(0),
        )?;
        ensure!(!variant, "Variants report authored coverage only.");
        Ok(json!({"id":id,"studied":studied_coverage(&tx, &id)?}))
    })
    .await
    .map(crate::json_view::json_view)
    .map_err(crate::http_result::ApiError)
}

pub fn selected(c: &Connection, id: &str, index: usize) -> Result<(Scan, i64, Gap)> {
    let (scan, rev) = scan_metadata(c, id)?;
    let gap = gap_chunk(c, id, index / PAGE_SIZE)?
        .into_iter()
        .nth(index % PAGE_SIZE)
        .context("Unknown coverage gap")?;
    Ok((scan, rev, gap))
}

/// A retained forecast proposes a candidate; current repertoire facts authorize
/// its continuation. The forecast's probability and publication basis stay immutable.
pub(crate) fn revalidate_scoped_gap(
    db: &Connection,
    id: &str,
    scan: &Scan,
    recorded_revision: i64,
    gap: &Gap,
    variant_book: Option<&crate::opening_variants::Book>,
    stopped: &dyn Fn() -> bool,
) -> Result<i64> {
    ensure!(!stopped(), optional_read::Unavailable);
    let current = revision(db, &scan.repertoire)?;
    // An older base forecast's model does not change an unchanged authored reply revision.
    if (scan.variant.is_none() && current == recorded_revision)
        || fresh(db, id, scan, recorded_revision)? {
        return Ok(current);
    }
    let dataset = crate::db::dataset(db)?;
    ensure!(report_proves_gap_routes(db, &dataset, id, scan, recorded_revision)?, catalog::Stale);
    catalog::existing_repertoire(db, &scan.repertoire, &scan.color)?;
    let lead = recorded_lead_in(scan, gap);
    let target = chess::board_at(&lead, lead.moves.len())?;
    use pgn_reader::shakmaty::Position;
    ensure!(chess::position_id(&target) == chess::position_id(&chess::position(&gap.fen)?)
        && chess::color_name(target.turn()) == scan.color
        && chess::within_learner_horizon(&target, target.turn(), scan.through)
        && !target.is_game_over(), catalog::Stale);
    let position = chess::position_id(&target);
    if let Some(book) = variant_book {
        book.validate_forecast_gap(&lead, scan.route.moves.len(), &scan.color, gap.variant_owned, stopped)?;
    } else {
        ensure!(scan.variant.is_none(), catalog::Stale);
        ensure!(catalog::current_opening_reply(db, &scan.repertoire, &position)?.is_none(), catalog::Stale);
        chess::visit_route(&lead, |ply, board, movement| {
            ensure!(!stopped(), optional_read::Unavailable);
            if ply >= scan.route.moves.len() && chess::color_name(board.turn()) == scan.color {
                ensure!(catalog::coverage_reply_move(db, &scan.repertoire, &scan.color, &chess::position_id(board))?
                    .as_deref() == Some(chess::uci(movement).as_str()), catalog::Stale);
            }
            Ok(())
        })?;
    }
    Ok(current)
}

#[derive(Deserialize)]
pub(crate) struct InspectGap {
    dataset: String,
    ordinal: usize,
}

pub(crate) async fn inspect_gap(
    database: std::path::PathBuf,
    id: String,
    address: InspectGap,
    withheld: WithheldPositions,
) -> ViewResult {
    optional_read::read_until(optional_read::Reader::CoverageGapInspection, database, move |db, stopped| {
        let tx = db.transaction()?;
        crate::db::check_dataset(&tx, &address.dataset)?;
        let (scan, revision, gap) = selected(&tx, &id, address.ordinal)?;
        let protected = withheld(&tx)?;
        let basis = crate::opening_disclosure::basis(&protected);
        let check = || { ensure!(!stopped(), optional_read::Unavailable); Ok(()) };
        if !protected.is_empty() {
            let mut concealed = !report_proves_gap_routes(&tx, &address.dataset, &id, &scan, revision)?
                || protected.contains(&chess::position_id(&chess::position(&gap.fen)?));
            for suffix in gap.routes() {
                if concealed { break; }
                concealed = chess::route_crosses_positions(&lead_in(&scan, suffix), &protected, &check)?;
            }
            if concealed {
                return Ok(json!({"status":"withheld","id":id,"dataset":address.dataset,
                    "ordinal":address.ordinal,"disclosure_basis":basis}));
            }
        }
        let result = (|| -> Result<()> {
            let book = if let Some(variant) = scan.variant.as_ref() {
                if fresh(&tx, &id, &scan, revision)? { None } else {
                    ensure!(report_proves_gap_routes(&tx, &address.dataset, &id, &scan, revision)?, catalog::Stale);
                    Some(crate::opening_variants::resolve_scoped_gap(&tx, &scan.repertoire, &scan.color, variant, stopped)?)
                }
            } else { None };
            revalidate_scoped_gap(&tx, &id, &scan, revision, &gap, book.as_ref(), stopped)?;
            Ok(())
        })();
        let status = match result {
            Ok(()) => "ready",
            Err(error) if error.is::<catalog::Stale>() => "stale",
            Err(error) => return Err(error),
        };
        Ok(json!({"status":status,"id":id,"dataset":address.dataset,"ordinal":address.ordinal,
            "disclosure_basis":basis}))
    }).await.map(crate::json_view::json_view).map_err(ApiError)
}

pub fn recorded_lead_in(scan: &Scan, gap: &Gap) -> chess::Route {
    lead_in(scan, &gap.moves)
}

fn lead_in(scan: &Scan, suffix: &[String]) -> chess::Route {
    let mut route = scan.route.clone();
    route.moves.extend(suffix.iter().cloned());
    route
}

#[derive(Clone, Deserialize)]
pub struct Apply {
    command: String,
    dataset: Option<String>,
}

static APPLY: Semaphore = Semaphore::const_new(1);

pub(crate) async fn drain() {
    let _rank_apply = APPLY.acquire().await;
    scan::drain().await;
    priority::drain().await;
}

fn apply_receipt(db: &Connection, report: &str, command: &str) -> Result<Option<Value>> {
    let prior: Option<(String, usize)> = db.query_row(
        "SELECT report,cards FROM applied_forecast WHERE command=?1",
        [command],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    prior.map(|(prior, cards)| {
        ensure!(prior == report, "Apply identity already used");
        Ok(json!({"id":report,"command":command,"cards":cards}))
    }).transpose()
}

fn allow_apply_receipt_reads(db: &Connection) {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    db.authorizer(Some(|event: AuthContext<'_>| match event.action {
        AuthAction::Read { table_name: "metadata", column_name: "dataset" }
        | AuthAction::Read { table_name: "applied_forecast", column_name: "command" | "report" | "cards" }
        // Journals predating the dataset field still establish provenance
        // from the original immutable report identifier and its metadata.
        | AuthAction::Read { table_name: "coverage_report", column_name: "id" | "request" | "revision" }
        | AuthAction::Select
        | AuthAction::Transaction { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }));
}

pub async fn apply(
    database: std::path::PathBuf,
    writer: crate::writer::Writer,
    id: String,
    input: Apply,
) -> ApiResult {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    if input.command.len() != 36 || !input.command.is_ascii() {
        return Err(ApiError(anyhow::anyhow!("Invalid apply command")));
    }
    let probe_report = id.clone();
    let probe = input.clone();
    if let Some(prior) = crate::optional_read::read_value(
        crate::optional_read::Reader::CoverageApplyReceipt,
        database.clone(),
        move |db, _| {
            allow_apply_receipt_reads(db);
            let tx = db.transaction()?;
            check_command_dataset(&tx, probe.dataset.as_deref(), &probe_report)?;
            apply_receipt(&tx, &probe_report, &probe.command)
        },
    ).await.map_err(ApiError)? {
        return Ok(Json(prior));
    }
    let permit = APPLY
        .try_acquire()
        .map_err(|_| ApiError(crate::writer::Unavailable.into()))?;
    let reply = crate::command_delivery::dispatch_before(deadline, move || -> Result<Value> {
        let _permit = permit;
        let shutdown = writer.stopping();
        let stopped = move || std::time::Instant::now() >= deadline || *shutdown.borrow();
        ensure!(!stopped(), crate::writer::Unavailable);
        let prepared = (|| {
            let mut db = Database::read_with_busy_timeout(&database, std::time::Duration::ZERO)?;
            let interrupt = stopped.clone();
            db.progress_handler(1000, Some(interrupt));
            let tx = db.transaction()?;
            let dataset = check_command_dataset(&tx, input.dataset.as_deref(), &id)?;
            if let Some(prior) = apply_receipt(&tx, &id, &input.command)? {
                return Ok(Err(prior));
            }
            let (scan, revision) = scan_metadata(&tx, &id)?;
            ensure!(scan.variant.is_none(), "Variant coverage does not publish a Study order.");
            let (model, reach): (String, String) = tx.query_row(
                "SELECT v.model_id,i.reach FROM coverage_view v JOIN coverage_rank_input i USING(report_id) WHERE report_id=?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            ensure!(serde_json::from_str::<ForecastModel>(&model)?.is_current(), SupersededModel);
            ensure!(fresh(&tx, &id, &scan, revision)?, crate::catalog::Stale);
            let reach: HashMap<String, f64> = serde_json::from_str(&reach)?;
            let cards = reach.len();
            let order = crate::opening_rank::StagedOrder::prepare_until(&tx, &id, &reach, &stopped)?;
            tx.commit()?;
            Ok::<_, anyhow::Error>(Ok((scan.repertoire, revision, order, cards, dataset)))
        })();
        ensure!(!stopped(), crate::writer::Unavailable);
        let (repertoire, rev, order, cards, dataset) = match prepared? {
            Ok(plan) => plan,
            Err(prior) => return Ok(prior),
        };
        let staged = order.stage(&writer, deadline, &dataset)?;
        writer.background_until(deadline, move |c| {
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            crate::db::check_dataset(&tx, &dataset)?;
            if let Some(prior) = apply_receipt(&tx, &id, &input.command)? {
                return Ok(prior);
            }
            ensure!(
                revision(&tx, &repertoire)? == rev,
                crate::catalog::Stale
            );
            staged.publish(&tx)?;
            tx.execute(
                "INSERT INTO applied_forecast(command,report,cards) VALUES(?1,?2,?3)",
                (&input.command, &id, cards),
            )?;
            tx.commit()?;
            Ok(json!({"id":id,"command":input.command,"cards":cards}))
        })
    })
    .await?;
    Ok(Json(reply))
}

#[cfg(test)]
mod tests;
