use crate::{ApiError, ApiResult, Database, ViewResult, catalog, chess, optional_read};
use anyhow::{Context, Result, ensure};
use axum::Json;
#[cfg(test)]
use axum::extract::{Path, State};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::Semaphore;

pub(crate) type WithheldPositions = fn(&Connection) -> Result<Vec<String>>;

#[derive(Debug)]
pub(crate) struct Withheld;

impl std::fmt::Display for Withheld {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("Saved replies are hidden during your active Study exercise.")
    }
}

impl std::error::Error for Withheld {}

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
    probability: f64,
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

const CURRENT_MODEL: &str = "maia3-5m-1500-history-v1";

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
    model: ForecastModel,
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
        ensure!(
            forecast.gaps.len() <= MAX_NODES && forecast.paths.len() <= MAX_NODES,
            "Coverage forecast exceeds its node budget"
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
            model: forecast.model,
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
                serde_json::to_string(&self.model)?,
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

pub mod review;
mod scan;
pub use catalog::authored_reply_revision as revision;
pub use scan::{ScanFailure, start};
#[cfg(test)]
pub(crate) use scan::{ProcessFixture, hold_shutdown_reaper};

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
        CURRENT_MODEL,
        dataset,
        &revision.to_string(),
        &serde_json::to_string(scan)?,
    ]))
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
            scan.variant.is_none() && base_report_id(&dataset, revision, &scan)? == report,
            crate::db::DatasetMismatch
        );
    }
    Ok(dataset)
}

pub(crate) fn fresh(db: &Connection, id: &str, scan: &Scan, rev: i64) -> Result<bool> {
    let Some(variant) = &scan.variant else {
        return Ok(revision(db, &scan.repertoire)? == rev);
    };
    let expected: (i64, i64) = db.query_row(
        "SELECT base_lines,variant_revision FROM coverage_variant_report WHERE report=?1 AND variant=?2",
        (id, variant), |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let current = crate::opening_variants::basis(db, &scan.repertoire, &scan.color, variant);
    match current {
        Ok(current) => {
            Ok((current.replies, current.lines, current.variant) == (rev, expected.0, expected.1))
        }
        Err(error) if error.is::<crate::catalog::MissingRepertoire>() => Ok(false),
        Err(error) => Err(error),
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

fn route_disclosed(route: &chess::Route, withheld: &[String]) -> Result<bool> {
    if withheld.is_empty() {
        return Ok(true);
    }
    let mut disclosed = true;
    chess::visit_route(route, |_, board, _| {
        disclosed &= !withheld.contains(&chess::position_id(board));
        Ok(())
    })?;
    Ok(disclosed)
}

fn page_view(db: &Connection, id: &str, offset: usize, withheld: &[String]) -> Result<Value> {
    let (scan, rev) = scan_metadata(db, id)?;
    let starting_line_disclosed = route_disclosed(&scan.route, withheld)?;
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
    header["stale"] = json!(!fresh(db, id, &scan, rev)?);
    if let Some(variant) = &scan.variant {
        header["variant_name"] = json!(crate::opening_variants::name(db, variant)?);
    }
    let dataset = crate::db::dataset(db)?;
    header["dataset"] = json!(dataset);
    header["id"] = json!(id);
    header["scan"] = serde_json::to_value(&scan)?;
    if !starting_line_disclosed {
        header["scan"]["route"] = Value::Null;
    }
    header["gaps"] = gaps.into_iter().map(|gap| {
        if !starting_line_disclosed || (!withheld.is_empty()
            && !route_disclosed(&recorded_lead_in(&scan, &gap), withheld)?)
        {
            Ok(json!({"withheld":true,"probability":gap.probability}))
        } else {
            Ok(serde_json::to_value(gap)?)
        }
    }).collect::<Result<Vec<_>>>()?.into();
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
    database: std::path::PathBuf, id: String, page: Page, withheld_positions: WithheldPositions,
) -> ViewResult {
    crate::optional_read::read(optional_read::Reader::CoverageGaps, database, move |c| {
        let tx = c.transaction()?;
        let withheld = withheld_positions(&tx)?;
        allow_gap_page_reads(&tx);
        page_view(&tx, &id, page.offset, &withheld)
    })
    .await
    .map(crate::json_view::json_view)
    .map_err(crate::ApiError)
}

pub async fn report_identity(database: std::path::PathBuf, id: String) -> ViewResult {
    crate::optional_read::read(optional_read::Reader::CoverageReportIdentity, database, move |db| {
        allow_coverage_command_reads(db, false);
        let tx = db.transaction()?;
        let dataset = check_command_dataset(&tx, None, &id)?;
        Ok(json!({"id":id,"dataset":dataset,"verified_dataset":dataset}))
    }).await.map(crate::json_view::json_view).map_err(crate::ApiError)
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
    .map_err(crate::ApiError)
}

pub fn selected(c: &Connection, id: &str, index: usize) -> Result<(Scan, i64, Gap)> {
    let (scan, rev) = scan_metadata(c, id)?;
    let gap = gap_chunk(c, id, index / PAGE_SIZE)?
        .into_iter()
        .nth(index % PAGE_SIZE)
        .context("Unknown coverage gap")?;
    Ok((scan, rev, gap))
}

pub fn recorded_lead_in(scan: &Scan, gap: &Gap) -> chess::Route {
    let mut route = scan.route.clone();
    route.moves.extend(gap.moves.iter().cloned());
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

fn allow_coverage_command_reads(db: &Connection, receipt: bool) {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    db.authorizer(Some(move |event: AuthContext<'_>| match event.action {
        AuthAction::Read { table_name: "applied_forecast", column_name: "command" | "report" | "cards" }
            if receipt => Authorization::Allow,
        AuthAction::Read { table_name: "metadata", column_name: "dataset" }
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
            allow_coverage_command_reads(db, true);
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
    let reply = crate::dispatch_before(deadline, move || -> Result<Value> {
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
            ensure!(self::revision(&tx, &scan.repertoire)? == revision, crate::catalog::Stale);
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
mod tests {
    use super::*;
    use axum::{body::to_bytes, response::IntoResponse};

    #[test]
    fn apply_receipt_migration_preserves_count_and_rejects_inconsistent_sources() -> Result<()> {
        for (projection, report, expected) in [
            (None, r#"{"reach":{"a":1.0,"b":0.5}}"#, Some(2)),
            (Some(2), r#"{"reach":{"a":1.0,"b":0.5}}"#, Some(2)),
            (Some(3), r#"{"reach":{"a":1.0,"b":0.5}}"#, None),
            (None, r#"{"reach":{"a":1.0,"a":0.5}}"#, None),
            (None, r#"{"reach":[]}"#, None),
        ] {
            let directory = tempfile::tempdir()?;
            let path = directory.path().join("coverage-apply-migration.sqlite3");
            let old = Database::predecessor(&path, 77)?;
            old.execute(
                "INSERT INTO coverage_report VALUES ('proof','book',0,'{}',?1)",
                [report],
            )?;
            old.execute("INSERT INTO applied_forecast VALUES ('accepted','proof')", [])?;
            if let Some(cards) = projection {
                old.execute("INSERT INTO coverage_rank_input VALUES ('proof','{}',?1)", [cards])?;
            }
            drop(old);
            let migrated = Database::migrate_games(&path);
            if let Some(cards) = expected {
                migrated?;
                let db = Database::init(&path)?;
                assert_eq!(apply_receipt(&db, "proof", "accepted")?,
                    Some(json!({"id":"proof","command":"accepted","cards":cards})));
            } else {
                assert!(migrated.is_err());
                let db = Connection::open(&path)?;
                assert_eq!(Database::version(&db)?, 77);
                assert_eq!(db.query_row(
                    "SELECT report FROM applied_forecast WHERE command='accepted'", [], |r| r.get::<_, String>(0),
                )?, "proof");
            }
        }
        Ok(())
    }

    #[test]
    fn predecessor_report_proves_only_its_original_dataset() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let original = Database::init(&directory.path().join("original.sqlite"))?;
        let replacement = Database::init(&directory.path().join("replacement.sqlite"))?;
        let dataset = crate::db::dataset(&original)?;
        let wrong_dataset = crate::db::dataset(&replacement)?;
        assert_ne!(dataset, wrong_dataset);
        let scan = Scan {
            repertoire: "copied-repertoire".into(),
            color: "white".into(),
            variant: None,
            dataset: None,
            route: chess::parse_gap_pgn("1. e4 *")?.main,
            through: 10,
        };
        let revision = 3;
        let id = base_report_id(&dataset, revision, &scan)?;
        let snapshot = serde_json::to_string(&scan)?;
        for db in [&original, &replacement] {
            db.execute(
                "INSERT INTO coverage_report VALUES(?1,?2,?3,?4,'{}')",
                (&id, &scan.repertoire, revision, &snapshot),
            )?;
        }
        assert_eq!(check_command_dataset(&original, None, &id)?, dataset);
        assert!(
            check_command_dataset(&replacement, None, &id)
                .unwrap_err()
                .is::<crate::db::DatasetMismatch>()
        );
        assert!(
            check_command_dataset(&replacement, Some(&dataset), &id)
                .unwrap_err()
                .is::<crate::db::DatasetMismatch>()
        );
        Ok(())
    }

    #[test]
    fn coverage_pages_do_not_read_learning_or_forecast_and_summary_is_current() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("views.sqlite");
        let db = Database::init(&database)?;
        let scan = Scan {
            variant: None,
            dataset: None,
            repertoire: "fixture".into(),
            color: "white".into(),
            through: 10,
            route: chess::Route {
                fen: "fixture".into(),
                moves: vec![],
            },
        };
        let forecast = Forecast {
            model: ForecastModel::Maia3,
            gaps: (0..65)
                .map(|index| Gap {
                    variant_owned: false,
                    fen: index.to_string(),
                    moves: vec![],
                    probability: 0.01,
                })
                .collect(),
            reach: HashMap::new(),
            paths: vec![
                (vec!["first".into()], 0.25),
                (vec!["first".into(), "second".into()], 0.5),
            ],
            ended: 0.0,
            conflict: 0.0,
            unresolved: 0.25,
        };
        db.execute(
            "INSERT INTO coverage_report VALUES('fixture','fixture',0,?1,?2)",
            (
                serde_json::to_string(&scan)?,
                serde_json::to_string(&forecast)?,
            ),
        )?;
        backfill_views(&db)?;
        let gap_reader = Database::read(&database)?;
        allow_gap_page_reads(&gap_reader);
        for (offset, length) in [(0, 30), (29, 30), (60, 5), (65, 0)] {
            let page = page_view(&gap_reader, "fixture", offset, &[])?;
            let gaps = page["gaps"].as_array().unwrap();
            assert_eq!(gaps.len(), length);
            for (index, gap) in gaps.iter().enumerate() {
                assert_eq!(gap["fen"], (offset + index).to_string());
            }
        }
        assert_eq!(selected(&gap_reader, "fixture", 64)?.2.fen, "64");
        // The old combined route made this read before returning the page.
        assert!(studied_coverage(&gap_reader, "fixture").is_err());
        assert_eq!(studied_coverage(&db, "fixture")?, 0.0);
        for card in ["first", "second", "unrelated"] {
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                VALUES(?1,'tactic','fixture','white','fixture',?1,'[]')",
                [card],
            )?;
            db.execute("INSERT INTO learning VALUES(?1,1,1,1,10)", [card])?;
            assert_eq!(
                studied_coverage(&db, "fixture")?,
                if card == "first" { 0.25 } else { 0.75 }
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn mounted_gap_review_withholds_a_covered_reply_during_blind_study() -> Result<()> {
        use axum::{ServiceExt, body::Body, http::Request, response::Response};

        async fn send<S>(mut routes: S, request: Request<Body>) -> Response
        where
            S: ServiceExt<Request<Body>, Response = Response, Error = std::convert::Infallible>,
        {
            routes.call(request).await.unwrap()
        }

        let directory = tempfile::tempdir()?;
        let database = directory.path().join("gap-review.sqlite");
        let db = Database::init(&database)?;
        let fen = chess::fen(&chess::position("")?);
        let route = chess::Route { fen: fen.clone(), moves: vec![] };
        let repertoire = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Opening".into(),
                color: "white".into(),
                route: chess::Route { moves: vec!["e2e4".into()], ..route.clone() },
                start_at: 0,
            },
            None,
        )?;
        let scan = Scan {
            repertoire: repertoire.clone(), color: "white".into(), variant: None,
            dataset: None, route, through: 4,
        };
        let forecast: Forecast = serde_json::from_value(json!({
            "model":CURRENT_MODEL, "gaps":[
                {"fen":fen,"moves":[],"probability":0.4},
                {"fen":chess::fen(&chess::board_at(&chess::parse_gap_pgn("1. e4 e5")?.main, 2)?),
                 "moves":["e2e4","e7e5"],"probability":0.6}
            ],
            "reach":{},"paths":[],"ended":0.,"conflict":0.,"unresolved":0.
        }))?;
        db.execute(
            "INSERT INTO coverage_report VALUES('fixture',?1,?2,?3,?4)",
            (&repertoire, revision(&db, &repertoire)? - 1, serde_json::to_string(&scan)?,
             serde_json::to_string(&forecast)?),
        )?;
        let protected_scan = Scan {
            route: chess::parse_gap_pgn("1. e4 e5")?.main,
            ..scan
        };
        let dataset = crate::db::dataset(&db)?;
        let revision = revision(&db, &repertoire)?;
        let protected_report = base_report_id(&dataset, revision, &protected_scan)?;
        let protected_forecast: Forecast = serde_json::from_value(json!({
            "model":CURRENT_MODEL, "gaps":[], "reach":{},"paths":[],"ended":0.,
            "conflict":0.,"unresolved":0.
        }))?;
        db.execute(
            "INSERT INTO coverage_report VALUES(?1,?2,?3,?4,?5)",
            (&protected_report, &repertoire, revision, serde_json::to_string(&protected_scan)?,
             serde_json::to_string(&protected_forecast)?),
        )?;
        backfill_views(&db)?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('blind','tactic','Blind test','white',?1,?2,'[\"e2e4\"]')",
            (&fen, chess::position_id(&chess::position(&fen)?)),
        )?;
        crate::study_store::issue(&db, Some(("blind", "tactic")))?;
        let writer = crate::writer::Writer::start(Database::init(&database)?, None)?;
        let runtime = std::sync::Arc::new(crate::Runtime::new(database.clone(), writer, None));
        let read = |request| async {
            let routes = crate::router(directory.path(), 0, runtime.clone());
            let response = send(routes, request).await;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 4096).await?;
            Ok::<Value, anyhow::Error>(serde_json::from_slice(&bytes)?)
        };
        let review = || {
            Request::post("/api/coverage/gaps/review")
                .header("host", "127.0.0.1:0")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"report":"fixture","gap":0}"#))
        };
        let gaps = || Request::get("/api/coverage/fixture/gaps").header("host", "127.0.0.1:0").body(Body::empty());
        let data_version = || db.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0));
        let before = data_version()?;
        let protected = read(Request::get(format!("/api/coverage/{protected_report}/gaps"))
            .header("host", "127.0.0.1:0").body(Body::empty())?).await?;
        assert!(protected["scan"]["route"].is_null());
        assert_eq!(protected["dataset"], dataset);
        let identity = read(Request::get(format!("/api/coverage/{protected_report}/identity"))
            .header("host", "127.0.0.1:0").body(Body::empty())?).await?;
        assert_eq!(identity, json!({"id":protected_report,"dataset":dataset,"verified_dataset":dataset}));
        assert_eq!(read(gaps()?).await?["gaps"][1], json!({"withheld":true,"probability":0.6}));
        assert_eq!(read(review()?).await?, json!({"report":"fixture","gap":0,"status":"withheld"}));
        assert_eq!(data_version()?, before);
        crate::study_store::issue(&db, None)?;
        assert_eq!(read(gaps()?).await?["gaps"][1]["moves"], json!(["e2e4","e7e5"]));
        assert_eq!(read(review()?).await?, json!({"report":"fixture","gap":0,"status":"covered","san":"e4"}));
        Ok(())
    }

    #[tokio::test]
    async fn old_report_preserves_commands_but_cannot_set_a_new_order() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("tempo.sqlite3");
        let mut c = Database::init(&database)?;
        let start = chess::position("")?;
        let scan = Scan {
            variant: None,
            dataset: None,
            repertoire: catalog::save_opening(
                &c,
                &catalog::OpeningInput {
                    name: "Test opening".into(),
                    color: "white".into(),
                    route: chess::Route {
                        fen: chess::fen(&start),
                        moves: vec!["e2e4".into()],
                    },
                    start_at: 0,
                },
                None,
            )?,
            color: "white".into(),
            route: chess::Route {
                fen: chess::fen(&start),
                moves: vec![],
            },
            through: 2,
        };
        crate::queue_store::seed_batch(&mut c)?;
        let revision = revision(&c, &scan.repertoire)?;
        let mut gap = start.clone();
        for movement in ["e2e4", "e7e5"] {
            use pgn_reader::shakmaty::Position;
            let played = chess::parse_move(&gap, movement)?;
            gap.play_unchecked(played);
        }
        let card: String = c.query_row("SELECT id FROM cards WHERE kind='opening'", [], |row| {
            row.get(0)
        })?;
        let mut report = json!({
            "gaps": [{"fen":chess::fen(&gap), "moves":["e2e4","e7e5"],"probability":1.0}],
            "reach": {card.clone(): 1.0}, "paths":[], "ended":0., "conflict":0., "unresolved":0.
        });
        for id in ["old", "new"] {
            if id == "new" {
                report["model"] = json!(CURRENT_MODEL);
            }
            c.execute(
                "INSERT INTO coverage_report VALUES (?1,?2,?3,?4,?5)",
                (
                    id,
                    &scan.repertoire,
                    revision,
                    serde_json::to_string(&scan)?,
                    report.to_string(),
                ),
            )?;
        }

        backfill_views(&c)?;
        c.execute("INSERT INTO coverage_rank_input SELECT id,json_extract(report,'$.reach'),1 FROM coverage_report", [])?;
        let accepted = "11111111-1111-4111-8111-111111111111";
        let next = "22222222-2222-4222-8222-222222222222";
        c.execute("INSERT INTO applied_forecast VALUES (?1,'old',1)", [accepted])?;
        let dataset = crate::db::dataset(&c)?;
        let wrong = Database::init(&directory.path().join("wrong.sqlite3"))?;
        wrong.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES(?1,'tactic','Copied row','white',?2,?1,'[]')",
            (&card, chess::fen(&start)),
        )?;
        assert_eq!(
            wrong.execute(
                "UPDATE prepared_queue SET rank_a=7 WHERE card_id=?1",
                [&card]
            )?,
            1
        );
        let wrong_writes = wrong.total_changes();
        let wrong_writer = crate::writer::Writer::start(wrong, None)?;
        let error = apply(
            database.clone(),
            wrong_writer.clone(),
            "new".into(),
            Apply {
                dataset: Some(dataset.clone()),
                command: next.into(),
            },
        )
        .await
        .expect_err("a mismatched writer staged Coverage ranks");
        assert!(error.0.is::<crate::db::DatasetMismatch>(), "{:#}", error.0);
        let after = wrong_writer
            .submit_before(
                false,
                std::time::Instant::now() + std::time::Duration::from_secs(2),
                None,
                |db| Ok(db.total_changes()),
            )?
            .wait()
            .await?;
        assert_eq!(after, wrong_writes);
        let app = std::sync::Arc::new(crate::Runtime::new(
            database.clone(),
            crate::writer::Writer::start(c, None)?,
            Some(crate::uploads::Staging::start(&database)?),
        ));
        let order = |id: &str, command: &str| {
            crate::http_analysis::apply_coverage(
                State(axum::extract::FromRef::from_ref(&app)),
                Path(id.into()),
                Json(Apply {
                    dataset: Some(dataset.clone()),
                    command: command.into(),
                }),
            )
        };
        for (id, superseded) in [("old", true), ("new", false)] {
            let response = crate::http_analysis::coverage_gaps(
                State(axum::extract::FromRef::from_ref(&app)),
                Path(id.into()),
                axum::extract::Query(Page::default()),
            )
            .await
            .map_err(|error| error.0)?;
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 65_536).await?)?;
            assert_eq!(body["model_superseded"], superseded);
            assert_eq!(body["stale"], false);
        }
        let optional_reads = crate::optional_read::hold_optional_projections(&database).await?;
        let replay = order("old", accepted).await.map_err(|error| error.0)?;
        assert_eq!(replay["command"], accepted);
        let rejected = order("old", next)
            .await
            .expect_err("old report accepted")
            .into_response();
        assert_eq!(rejected.status(), axum::http::StatusCode::CONFLICT);
        let body: Value = serde_json::from_slice(&to_bytes(rejected.into_body(), 65_536).await?)?;
        assert_eq!(body["code"], "coverage_model_superseded");
        let applied = order("new", next).await.map_err(|error| error.0)?;
        assert_eq!(applied["cards"], 1);

        // Lose the rank projection after the accepted transaction. A real
        // HTTP replay must recover the addressed receipt even with the
        // single staging slot held, and must produce no writer changes.
        let held_apply = APPLY.try_acquire()?;
        Database::open(&database)?.execute_batch("DROP TABLE coverage_rank_input")?;
        let writer_changes = |app: &crate::Runtime| app.test_writer().submit(false, |db| Ok(db.total_changes()));
        let before_replay = writer_changes(&app)?.wait().await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let routes = crate::router(directory.path(), port, app.clone());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await });
        let replay = reqwest::Client::builder().timeout(std::time::Duration::from_secs(2)).build()?
            .post(format!("http://127.0.0.1:{port}/api/coverage/new/apply"))
            .json(&json!({"command":next,"dataset":dataset}))
            .send().await;
        server.abort();
        assert_eq!(replay?.error_for_status()?.json::<Value>().await?, applied.0);
        assert_eq!(writer_changes(&app)?.wait().await?, before_replay);
        drop(optional_reads);
        drop(held_apply);

        let draft = json!({"report":"old","gap":0,"pgn":"1. e4 e5 2. Nf3"});
        let preview = crate::http_analysis::preview_gap_edit(
            State(axum::extract::FromRef::from_ref(&app)),
            Json(serde_json::from_value(draft.clone())?),
        )
        .await
        .map_err(|error| error.0)?;
        let save = json!({"draft":draft,"command":preview["command"],"dataset":dataset});
        let submit = || {
            crate::http_analysis::save_gap(
                State(axum::extract::FromRef::from_ref(&app)),
                Json(serde_json::from_value(save.clone()).unwrap()),
            )
        };
        let receipt = submit().await.map_err(|error| error.0)?;
        assert_eq!(submit().await.map_err(|error| error.0)?.0, receipt.0);
        let c = Database::read(&database)?;
        let receipts: i64 = c.query_row("SELECT count(*) FROM gap_save_receipt", [], |row| {
            row.get(0)
        })?;
        assert_eq!(receipts, 1);
        Ok(())
    }
}
