//! Ranking for the first missing learner reply in a saved Coverage scope.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use serde::Serialize;
use serde::Deserialize;
use std::{path::{Path, PathBuf}, time::{Duration, Instant}};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use pgn_reader::shakmaty::{Color, Position};
use crate::{catalog, db, games, Database, ApiError, ApiResult, ViewResult, optional_read, writer};

use crate::chess::Route;
use crate::{chess, game_opening_review::{self, CoverageEncounter, CoverageReply}};

const MAIA_PRIOR_GAMES: f64 = 20.0;
const HORIZON: u32 = 10;
const MAX_SCOPES: usize = 128;
const MAX_ROWS: usize = 32_768;
const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const WORK_LIMIT: Duration = Duration::from_secs(600);
static PREPARATION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Serialize, PartialEq, Eq)]
struct Basis {
    dataset: String,
    day: String,
    openings: i64,
    archive: String,
    model: &'static str,
}

fn basis(db: &Connection) -> Result<Basis> {
    Ok(Basis {
        dataset: db::dataset(db)?,
        day: chrono::Local::now().date_naive().to_string(),
        openings: crate::opening_book::revision(db)?,
        archive: games::pattern_revision(db)?,
        model: super::CURRENT_MODEL,
    })
}

struct Scope {
    scan: super::Scan,
    revision: i64,
    name: String,
}

fn scopes(db: &Connection, dataset: &str, stopped: &dyn Fn() -> bool) -> Result<Vec<Scope>> {
    let mut result = Vec::new();
    for color in ["white", "black"] {
        let mut after = String::new();
        while let Some(id) = catalog::next_repertoire(db, color, &after)? {
            ensure!(!stopped(), optional_read::Unavailable);
            let mut anchors = Vec::new();
            let complete = catalog::visit_game_pattern_routes(db, &id, color, stopped, |mut route, start| {
                route.moves.truncate(start);
                let board = chess::board_at(&route, route.moves.len())?;
                if board.fullmoves().get() < HORIZON ||
                    board.fullmoves().get() == HORIZON && chess::color_name(board.turn()) == color
                {
                    anchors.push(route);
                }
                Ok(())
            })?;
            ensure!(complete, "Repertoire exceeds the priority scope input limit");
            anchors.sort_by(|a, b| a.moves.len().cmp(&b.moves.len()).then(a.fen.cmp(&b.fen)).then(a.moves.cmp(&b.moves)));
            let mut roots: Vec<Route> = Vec::new();
            for route in anchors {
                if roots.iter().any(|root| root.fen == route.fen && route.moves.starts_with(&root.moves)) {
                    continue;
                }
                ensure!(result.len() + roots.len() < MAX_SCOPES, "Too many active opening scopes");
                roots.push(route);
            }
            let revision = super::revision(db, &id)?;
            let name = catalog::repertoire_label(db, &id, color)?.unwrap_or_default();
            for route in roots {
                result.push(Scope { revision, name: name.clone(), scan: super::Scan {
                    repertoire: id.clone(), color: color.into(), variant: None,
                    dataset: Some(dataset.into()), route, through: HORIZON,
                }});
            }
            after = id;
        }
    }
    Ok(result)
}

fn read_forecast(path: &Path, id: &str) -> Result<super::Forecast> {
    let db = Database::read_with_busy_timeout(path, Duration::ZERO)?;
    let report: String = db.query_row("SELECT report FROM coverage_report WHERE id=?1", [id], |row| row.get(0))?;
    Ok(serde_json::from_str(&report)?)
}

fn game_counts(path: &Path, scan: &super::Scan, captured: &Basis, deadline: Instant,
    shutdown: &tokio::sync::watch::Receiver<bool>) -> Result<GameCounts>
{
    let stopped = || Instant::now() >= deadline || *shutdown.borrow();
    let mut db = Database::read_with_busy_timeout(path, Duration::ZERO)?;
    let anchor = chess::position_id(&chess::board_at(&scan.route, scan.route.moves.len())?);
    let last_day = chrono::NaiveDate::parse_from_str(&captured.day, "%Y-%m-%d")?;
    let floor = (last_day - chrono::Days::new(29)).to_string();
    let learner = if scan.color == "white" { Color::White } else { Color::Black };
    let (replies, through) = {
        let tx = db.transaction()?;
        ensure!(basis(&tx)? == *captured, catalog::Stale);
        (catalog::coverage_replies(&tx, &scan.repertoire, &scan.color, &stopped)?, games::pattern_high_water(&tx)?)
    };
    let mut after = 0;
    let mut counts = GameCounts::new();
    let mut admitted = 0;
    while after < through {
        ensure!(!stopped(), optional_read::Unavailable);
        let tx = db.transaction()?;
        let page = games::pattern_page(&tx, after, through, 16)?;
        after = page.last().map_or(through, |game| game.ordinal);
        for row in page {
            if row.color != scan.color { continue; }
            let Some(day) = games::pattern_day(&tx, &row.id)? else { continue };
            if day < floor || day > captured.day { continue; }
            ensure!(admitted < 32_768, "Games coverage exceeds its recent archive limit");
            admitted += 1;
            let (game, color) = games::book_game(&tx, &row.id)?;
            ensure!(color == learner, catalog::Stale);
            counts.observe(row.id, &game, color, &anchor, scan.through, &replies, &stopped)?;
        }
    }
    Ok(counts)
}

/// The archive reader supplies only games in the requested time window. The
/// captured Openings facts are shared by every game in this scope.
pub(super) struct GameCounts {
    reached_anchor: u64,
    by_position: BTreeMap<String, (Vec<String>, BTreeSet<String>)>,
}

impl GameCounts {
    pub(super) fn new() -> Self {
        Self { reached_anchor: 0, by_position: BTreeMap::new() }
    }

    pub(super) fn observe(
        &mut self,
        game_id: String,
        game: &crate::game_ir::Mainline,
        learner: pgn_reader::shakmaty::Color,
        anchor: &str,
        horizon: u32,
        replies: &BTreeMap<String, Option<String>>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        let occurrence = game_opening_review::coverage_encounter(
            game, learner, anchor, horizon, |position| match replies.get(position) {
                None => CoverageReply::Missing,
                Some(Some(reply)) => CoverageReply::Authored(reply),
                Some(None) => CoverageReply::Unresolved,
            }, stopped,
        )?;
        match occurrence {
            CoverageEncounter::OutsideScope => {}
            CoverageEncounter::Reached => self.reached_anchor += 1,
            CoverageEncounter::Gap { position, suffix } => {
                self.reached_anchor += 1;
                self.by_position.entry(position).or_insert_with(|| (suffix, BTreeSet::new())).1.insert(game_id);
            }
        }
        Ok(())
    }
}

/// One source scope joins model and Games evidence without requiring either
/// optional source to furnish an answer.
pub(super) fn scope_gaps(
    scan: &super::Scan,
    scope: &str,
    reply_revision: i64,
    forecast: Option<&super::Forecast>,
    games: Option<GameCounts>,
) -> Result<Vec<ScopeGap>> {
    let mut model = BTreeMap::new();
    if let Some(forecast) = forecast {
        for gap in &forecast.gaps {
            let position = chess::position_id(&chess::position(&gap.fen)?);
            model.insert(position, (gap.moves.clone(), gap.probability));
        }
    }
    let positions = model.keys().chain(games.iter().flat_map(|games| games.by_position.keys()))
        .cloned().collect::<BTreeSet<_>>();
    let complete_forecast = forecast.is_some_and(|forecast| forecast.unresolved <= 0.000_000_01);
    Ok(positions.into_iter().filter_map(|position| {
        let prediction = model.get(&position);
        let observed = games.as_ref().and_then(|games| games.by_position.get(&position));
        let suffix = prediction.map(|(suffix, _)| suffix).or(observed.map(|(suffix, _)| suffix))?;
        let mut lead_in = scan.route.clone();
        lead_in.moves.extend_from_slice(suffix);
        Some(ScopeGap {
            lead_in, position, repertoire: scan.repertoire.clone(), color: scan.color.clone(),
            scope: scope.into(), reply_revision, anchor_plies: scan.route.moves.len(),
            maia: prediction.map(|(_, probability)| *probability).or_else(|| complete_forecast.then_some(0.0)),
            games: games.as_ref().map_or(GameEvidence::Unavailable, |games| GameEvidence::Complete {
                reached_anchor: games.reached_anchor,
                encounters: observed.map(|(_, ids)| ids.clone()).unwrap_or_default(),
            }),
        })
    }).collect())
}

pub(super) enum GameEvidence {
    Complete { reached_anchor: u64, encounters: BTreeSet<String> },
    Unavailable,
}

pub(super) struct ScopeGap {
    pub position: String,
    pub repertoire: String,
    pub color: String,
    pub scope: String,
    pub reply_revision: i64,
    pub anchor_plies: usize,
    pub lead_in: Route,
    pub maia: Option<f64>,
    pub games: GameEvidence,
}

#[derive(Deserialize, Serialize)]
pub(super) struct RankedGap {
    pub position: String,
    pub color: String,
    pub score: f64,
    pub maia: Option<f64>,
    pub encounters: Option<u64>,
    pub reached_anchor: Option<u64>,
    pub distinct_games: Option<u64>,
    pub provisional: bool,
    pub ranking_repertoire: String,
    pub owners: Vec<Owner>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Owner {
    repertoire: String,
    reply_revision: i64,
    anchor_plies: usize,
    lead_in: Route,
}

async fn prepare(path: PathBuf, writer: writer::Writer, expected_dataset: String) -> Result<()> {
    let deadline = Instant::now() + WORK_LIMIT;
    let shutdown = writer.stopping();
    let stopped = || Instant::now() >= deadline || *shutdown.borrow();
    let (captured, scopes) = {
        let scope_path = path.clone();
        let stop = shutdown.clone();
        tokio::task::spawn_blocking(move || -> Result<_> {
            let mut db = Database::read_with_busy_timeout(&scope_path, Duration::ZERO)?;
            db.progress_handler(1000, Some(move || Instant::now() >= deadline || *stop.borrow()));
            let tx = db.transaction()?;
            let captured = basis(&tx)?;
            ensure!(captured.dataset == expected_dataset, db::DatasetMismatch);
            let scopes = scopes(&tx, &captured.dataset, &|| Instant::now() >= deadline)?;
            Ok((captured, scopes))
        }).await??
    };
    let encoded_basis = serde_json::to_string(&captured)?;
    let generation = format!("{:032x}", rand::random::<u128>());
    let captured = std::sync::Arc::new(captured);
    let mut gaps = Vec::new();
    let mut summary = Vec::new();
    for scope in scopes {
        ensure!(!stopped(), optional_read::Unavailable);
        let id = super::base_report_id(&captured.dataset, scope.revision, &scope.scan)?;
        let games_path = path.clone();
        let games_scope = scope.scan.clone();
        let games_basis = captured.clone();
        let games_shutdown = shutdown.clone();
        let games = tokio::task::spawn_blocking(move || {
            game_counts(&games_path, &games_scope, &games_basis, deadline, &games_shutdown)
        });
        let report = tokio::time::timeout_at(deadline.into(), super::scan::prepare(
            path.clone(), writer.clone(), shutdown.clone(), scope.scan.clone(),
        )).await.ok().and_then(Result::ok);
        let games = games.await?.ok();
        let forecast = if let Some(report) = report.filter(|report| report == &id) {
            let forecast_path = path.clone();
            tokio::task::spawn_blocking(move || read_forecast(&forecast_path, &report)).await?.ok()
        } else { None };
        ensure!(!stopped(), optional_read::Unavailable);
        let mass = forecast.as_ref().map(|forecast| json!({
            "authored":forecast.paths.iter().map(|(_, mass)| mass).sum::<f64>(),
            "open":forecast.gaps.iter().map(|gap| gap.probability).sum::<f64>(),
            "ended":forecast.ended,"unresolved":forecast.unresolved
        }));
        summary.push(json!({
            "repertoire":scope.scan.repertoire,"name":scope.name,"color":scope.scan.color,
            "anchor":scope.scan.route,"maia":mass,
            "games":games.as_ref().map(|counts| counts.reached_anchor)
        }));
        gaps.extend(scope_gaps(&scope.scan, &id, scope.revision, forecast.as_ref(), games)?);
        ensure!(gaps.len() <= MAX_ROWS, "Priority gap projection exceeds its row budget");
    }
    let rows = rank(gaps)?;
    let mut encoded_bytes = 0usize;
    for (batch, chunk) in rows.chunks(96).enumerate() {
        let entries = chunk.iter().map(serde_json::to_string).collect::<Result<Vec<_>, _>>()?;
        encoded_bytes += entries.iter().map(String::len).sum::<usize>();
        ensure!(encoded_bytes <= MAX_OUTPUT_BYTES, "Priority gap projection exceeds its byte budget");
        let key = generation.clone();
        writer.optional_until(deadline.min(Instant::now() + Duration::from_secs(2)), move |db| {
            let tx = db.transaction()?;
            for (index, data) in entries.into_iter().enumerate() {
                tx.execute("INSERT INTO priority_gap_row VALUES(?1,?2,?3)", (&key, batch * 96 + index, data))?;
            }
            tx.commit()?;
            Ok(())
        }).await?;
    }
    let summary = serde_json::to_string(&summary)?;
    let total = rows.len();
    writer.optional_until(deadline.min(Instant::now() + Duration::from_secs(2)), move |db| {
        let tx = db.transaction()?;
        ensure!(basis(&tx)? == *captured, catalog::Stale);
        tx.execute(
            "INSERT OR REPLACE INTO priority_gap_head VALUES(1,?1,?2,?3,?4)",
            (&generation, encoded_basis, summary, total),
        )?;
        tx.commit()?;
        Ok(())
    }).await
}

pub(crate) async fn drain() {
    let _permit = PREPARATION.acquire().await;
}

pub(crate) fn selected(
    db: &Connection, generation: &str, ordinal: usize, repertoire: &str,
) -> Result<(super::Scan, i64, super::Gap)> {
    let payload: Option<String> = db.query_row(
        "SELECT payload FROM priority_gap_row WHERE generation=?1 AND ordinal=?2",
        (generation, ordinal), |row| row.get(0),
    ).optional()?;
    let Some(payload) = payload else { return Err(catalog::Stale.into()) };
    let row: RankedGap = serde_json::from_str(&payload)?;
    let owner = row.owners.into_iter().find(|owner| owner.repertoire == repertoire)
        .ok_or(catalog::Stale)?;
    let revision = super::revision(db, repertoire)?;
    if revision != owner.reply_revision {
        ensure!(crate::opening_browser::has_authored_prefix(
            db, repertoire, &row.color, &owner.lead_in, owner.anchor_plies,
        )?, catalog::Stale);
        chess::visit_route(&owner.lead_in, |index, board, movement| {
            if index >= owner.anchor_plies && chess::color_name(board.turn()) == row.color {
                let position = chess::position_id(board);
                let expected = catalog::current_opening_reply(db, repertoire, &position)?
                    .filter(|reply| !reply.quarantined).ok_or(catalog::Stale)?;
                let [reply]: [String; 1] = serde_json::from_str(&expected.answers)?;
                ensure!(reply == chess::uci(movement), catalog::Stale);
            }
            Ok(())
        })?;
    }
    let fen = chess::fen(&chess::board_at(&owner.lead_in, owner.lead_in.moves.len())?);
    ensure!(catalog::current_opening_reply(db, repertoire, &row.position)?.is_none(), catalog::Stale);
    Ok((super::Scan {
        repertoire: repertoire.into(), color: row.color, variant: None, dataset: None,
        route: owner.lead_in, through: HORIZON,
    }, revision, super::Gap { fen, variant_owned: false, moves: vec![], probability: row.maia.unwrap_or_default() }))
}

pub(crate) async fn refresh(path: PathBuf, writer: writer::Writer, dataset: String) -> ApiResult {
    let actual = optional_read::read_value(optional_read::Reader::CoverageGaps, path.clone(), |db, _| db::dataset(db))
        .await.map_err(ApiError)?;
    if actual != dataset {
        return Err(ApiError(db::DatasetMismatch.into()));
    }
    if let Ok(permit) = PREPARATION.try_acquire() {
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = prepare(path, writer, dataset).await {
                eprintln!("Priority gap preparation unavailable: {error:#}");
            }
        });
    }
    Ok(axum::Json(json!({"status":"preparing"})))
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
    repertoire: String,
}

pub(crate) async fn inspect(path: PathBuf, address: Address, withheld: super::WithheldPositions) -> ViewResult {
    optional_read::read(optional_read::Reader::CoverageGaps, path, move |db| {
        let tx = db.transaction()?;
        db::check_dataset(&tx, &address.dataset)?;
        let (scan, _, gap) = selected(&tx, &address.generation, address.ordinal, &address.repertoire)?;
        let protected = withheld(&tx)?;
        let position = chess::position_id(&chess::position(&gap.fen)?);
        if protected.contains(&position) || !super::route_disclosed(&scan.route, &protected)? {
            return Ok(json!({"status":"withheld"}));
        }
        Ok(json!({"status":"ready","route":scan.route,"color":scan.color,"position":position,
            "dataset":address.dataset,"generation":address.generation,"ordinal":address.ordinal,"repertoire":address.repertoire}))
    }).await.map(crate::json_view::json_view).map_err(ApiError)
}

pub(crate) async fn list(path: PathBuf, page: Page, withheld: super::WithheldPositions) -> ViewResult {
    optional_read::read(optional_read::Reader::CoverageGaps, path, move |db| {
        let tx = db.transaction()?;
        let current = basis(&tx)?;
        ensure!(current.dataset == page.dataset, db::DatasetMismatch);
        let running = PREPARATION.available_permits() == 0;
        let head: Option<(String, String, String, usize)> = tx.query_row(
            "SELECT generation,basis,summary,row_count FROM priority_gap_head WHERE singleton=1",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional()?;
        let Some((generation, prepared_basis, summary, total)) = head else {
            return Ok(json!({"status":if running {"preparing"} else {"unavailable"},"dataset":current.dataset}));
        };
        if page.generation.as_ref().is_some_and(|requested| requested != &generation) {
            return Ok(json!({"status":"changed","dataset":current.dataset}));
        }
        let protected = withheld(&tx)?;
        let mut query = tx.prepare("SELECT payload FROM priority_gap_row WHERE generation=?1 AND ordinal>=?2 ORDER BY ordinal LIMIT 30")?;
        let mut rows = query.query((&generation, page.offset))?;
        let mut gaps = Vec::new();
        while let Some(row) = rows.next()? {
            let mut gap: RankedGap = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            let mut allowed = Vec::new();
            for owner in gap.owners {
                if !protected.contains(&gap.position) && super::route_disclosed(&owner.lead_in, &protected)? {
                    allowed.push(owner);
                }
            }
            gap.owners = allowed;
            gaps.push(if gap.owners.is_empty() {
                json!({"withheld":true})
            } else { serde_json::to_value(gap)? });
        }
        let mut summary: Vec<Value> = serde_json::from_str(&summary)?;
        for scope in &mut summary {
            let route = serde_json::from_value(scope["anchor"].clone())?;
            if !super::route_disclosed(&route, &protected)? {
                scope["anchor"] = Value::Null;
            }
        }
        Ok(json!({"status":"ready","dataset":current.dataset,"generation":generation,
            "refreshing":running,"stale":prepared_basis != serde_json::to_string(&current)?,
            "summary":summary,"total":total,"gaps":gaps}))
    }).await.map(crate::json_view::json_view).map_err(ApiError)
}

type Score = (f64, Option<u64>, Option<f64>);

fn compare(a: Score, b: Score) -> std::cmp::Ordering {
    a.0.total_cmp(&b.0)
        .then(a.1.cmp(&b.1))
        .then(a.2.unwrap_or(-1.0).total_cmp(&b.2.unwrap_or(-1.0)))
}

fn score(maia: Option<f64>, count: Option<u64>, exposure: Option<u64>) -> Option<f64> {
    match (maia, count, exposure) {
        (Some(p), Some(count), Some(exposure)) => {
            Some((count as f64 + MAIA_PRIOR_GAMES * p) / (exposure as f64 + MAIA_PRIOR_GAMES))
        }
        (Some(p), _, _) => Some(p),
        (None, Some(count), Some(exposure)) if exposure > 0 => Some(count as f64 / exposure as f64),
        _ => None,
    }
}

pub(super) fn rank(scopes: Vec<ScopeGap>) -> Result<Vec<RankedGap>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for gap in scopes {
        ensure!(gap.maia.is_none_or(|p| (0.0..=1.0).contains(&p)), "Invalid Maia probability");
        let (count, exposure) = match &gap.games {
            GameEvidence::Complete { reached_anchor, encounters } => {
                let count = encounters.len() as u64;
                ensure!(count <= *reached_anchor, "Gap encounters exceed anchor exposure");
                (Some(count), Some(*reached_anchor))
            }
            GameEvidence::Unavailable => (None, None),
        };
        if let Some(rank) = score(gap.maia, count, exposure) {
            groups.entry((gap.color.clone(), gap.position.clone())).or_default()
                .push((gap, rank, count, exposure));
        }
    }
    let mut rows = Vec::with_capacity(groups.len());
    for ((color, position), mut scopes) in groups {
        scopes.sort_by(|a, b| compare((b.1, b.2, b.0.maia), (a.1, a.2, a.0.maia))
            .then_with(|| a.0.repertoire.cmp(&b.0.repertoire))
            .then_with(|| a.0.scope.cmp(&b.0.scope)));
        let (first, score, encounters, reached_anchor) = &scopes[0];
        let all_games_ready = scopes.iter().all(|(_, _, count, _)| count.is_some());
        let distinct_games = all_games_ready.then(|| {
            scopes.iter().flat_map(|(scope, _, _, _)| match &scope.games {
                GameEvidence::Complete { encounters, .. } => Some(encounters.iter()),
                GameEvidence::Unavailable => None,
            }.into_iter().flatten()).collect::<BTreeSet<_>>().len() as u64
        });
        let mut row = RankedGap {
            position, color, score: *score, maia: first.maia, encounters: *encounters,
            reached_anchor: *reached_anchor, distinct_games,
            provisional: scopes.iter().any(|(scope, _, count, _)| scope.maia.is_none() || count.is_none()),
            ranking_repertoire: first.repertoire.clone(), owners: Vec::new(),
        };
        let mut seen = BTreeSet::new();
        for (scope, _, _, _) in scopes {
            if seen.insert(scope.repertoire.clone()) {
                row.owners.push(Owner {
                    repertoire: scope.repertoire, reply_revision: scope.reply_revision,
                    anchor_plies: scope.anchor_plies,
                    lead_in: scope.lead_in,
                });
            }
        }
        rows.push(row);
    }
    rows.sort_by(|a, b| compare((b.score, b.encounters, b.maia), (a.score, a.encounters, a.maia))
        .then_with(|| a.position.cmp(&b.position))
        .then_with(|| a.color.cmp(&b.color)));
    Ok(rows)
}
