//! Ranking for the first missing learner reply in a saved Coverage scope.
use std::collections::{BTreeMap, BTreeSet};

use crate::{ApiError, ApiResult, Database, ViewResult, catalog, db, games, optional_read, writer};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::{Color, Position};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::chess::Route;
use crate::{
    chess,
    game_opening_review::{self, CoverageAnchor, CoverageEncounter, CoverageReply},
};

const MAIA_PRIOR_GAMES: f64 = 20.0;
const HORIZON: u32 = 10;
const MAX_SCOPES: usize = 128;
const MAX_ROWS: usize = 32_768;
// Games supplies at most 16 archive addresses per page.
const MAX_ARCHIVE_PAGES: usize = 8_192;
const ARCHIVE_INPUT_VERSION: &str = "authored-horizon-v1";
const MAX_ARCHIVE_PROOF_STEPS: usize = 262_144;
const MAX_ROW_PROOF_POSITIONS: usize = 128;
const MAX_PREPARATION_PROOF_POSITIONS: usize = 131_072;
const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const WORK_LIMIT: Duration = Duration::from_secs(600);
static PREPARATION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Serialize, PartialEq, Eq)]
struct Basis {
    dataset: String,
    day: String,
    openings: i64,
    archive: i64,
    archive_input: &'static str,
    model: &'static str,
    forecast_input: &'static str,
}

fn basis(db: &Connection) -> Result<Basis> {
    Ok(Basis {
        dataset: db::dataset(db)?,
        day: chrono::Local::now().date_naive().to_string(),
        openings: crate::opening_book::revision(db)?,
        archive: games::coverage_archive_revision(db)?,
        archive_input: ARCHIVE_INPUT_VERSION,
        model: super::CURRENT_MODEL,
        forecast_input: super::FORECAST_INPUT_VERSION,
    })
}

struct Scope {
    scan: super::Scan,
    anchor_line: String,
    revision: i64,
}

fn follows_published_replies(
    db: &Connection,
    repertoire: &str,
    color: &str,
    route: &Route,
    start: usize,
    stopped: &dyn Fn() -> bool,
) -> Result<bool> {
    let mut board = chess::board_at(route, start)?;
    for played in &route.moves[start..] {
        ensure!(!stopped(), optional_read::Unavailable);
        let movement = chess::parse_move(&board, played)?;
        if chess::color_name(board.turn()) == color {
            let position = chess::position_id(&board);
            let Some(published) = catalog::current_opening_reply(db, repertoire, &position)?
                .filter(|reply| !reply.quarantined)
            else {
                return Ok(false);
            };
            let [expected]: [String; 1] = serde_json::from_str(&published.answers)?;
            if expected != chess::uci(movement) {
                return Ok(false);
            }
        }
        board.play_unchecked(movement);
    }
    Ok(true)
}

fn scopes(db: &Connection, dataset: &str, stopped: &dyn Fn() -> bool) -> Result<Vec<Scope>> {
    let mut result = Vec::new();
    for learner in [Color::White, Color::Black] {
        let color = chess::color_name(learner);
        let mut after = String::new();
        while let Some(id) = catalog::next_repertoire(db, color, &after)? {
            ensure!(!stopped(), optional_read::Unavailable);
            let mut anchors = Vec::new();
            let complete =
                catalog::visit_coverage_anchors(db, &id, color, stopped, |line, route| {
                    let board = chess::board_at(&route, route.moves.len())?;
                    if chess::within_learner_horizon(&board, learner, HORIZON) {
                        anchors.push((line, route));
                    }
                    Ok(())
                })?;
            ensure!(
                complete,
                "Repertoire exceeds the priority scope input limit"
            );
            anchors.sort_by(|(a_line, a), (b_line, b)| {
                a.moves
                    .len()
                    .cmp(&b.moves.len())
                    .then(a.fen.cmp(&b.fen))
                    .then(a.moves.cmp(&b.moves))
                    .then(a_line.cmp(b_line))
            });
            let mut roots: Vec<(String, Route)> = Vec::new();
            for (line, route) in anchors {
                ensure!(!stopped(), optional_read::Unavailable);
                // Any witness from a shorter prefix also covers the suffix of the longest one.
                if let Some((_, root)) = roots
                    .iter()
                    .rev()
                    .find(|(_, root)| root.fen == route.fen && route.moves.starts_with(&root.moves))
                    && (root.moves.len() == route.moves.len()
                        || follows_published_replies(
                            db,
                            &id,
                            color,
                            &route,
                            root.moves.len(),
                            stopped,
                        )?)
                {
                    continue;
                }
                ensure!(
                    result.len() + roots.len() < MAX_SCOPES,
                    "Too many active opening scopes"
                );
                roots.push((line, route));
            }
            let revision = super::revision(db, &id)?;
            for (anchor_line, route) in roots {
                result.push(Scope {
                    revision,
                    anchor_line,
                    scan: super::Scan {
                        repertoire: id.clone(),
                        color: color.into(),
                        variant: None,
                        dataset: Some(dataset.into()),
                        route,
                        through: HORIZON,
                    },
                });
            }
            after = id;
        }
    }
    Ok(result)
}

fn read_forecast(path: &Path, id: &str) -> Result<super::Forecast> {
    let db = Database::read_with_busy_timeout(path, Duration::ZERO)?;
    let report: String = db.query_row(
        "SELECT report FROM coverage_report WHERE id=?1",
        [id],
        |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&report)?)
}

async fn reclaim(writer: &writer::Writer, deadline: Instant) -> Result<()> {
    loop {
        let more = writer.optional_until(deadline.min(Instant::now() + Duration::from_secs(2)), |db| {
            let tx = db.transaction()?;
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
            tx.commit()?;
            Ok(true)
        }).await?;
        if !more {
            return Ok(());
        }
    }
}

fn game_counts(
    path: &Path,
    scan: &super::Scan,
    captured: &Basis,
    deadline: Instant,
    shutdown: &tokio::sync::watch::Receiver<bool>,
    archive_pages: &mut usize,
) -> Result<GameCounts> {
    let stopped = || Instant::now() >= deadline || *shutdown.borrow();
    let mut db = Database::read_with_busy_timeout(path, Duration::ZERO)?;
    let db_shutdown = shutdown.clone();
    db.progress_handler(
        1000,
        Some(move || Instant::now() >= deadline || *db_shutdown.borrow()),
    );
    let last_day = chrono::NaiveDate::parse_from_str(&captured.day, "%Y-%m-%d")?;
    let floor = (last_day - chrono::Days::new(29)).to_string();
    let learner = if scan.color == "white" {
        Color::White
    } else {
        Color::Black
    };
    let anchor = CoverageAnchor::new(
        &chess::board_at(&scan.route, scan.route.moves.len())?, learner, scan.through,
    )?;
    let (replies, through) = {
        let tx = db.transaction()?;
        ensure!(basis(&tx)? == *captured, catalog::Stale);
        (
            catalog::coverage_replies(&tx, &scan.repertoire, &scan.color, &stopped)?,
            games::pattern_high_water(&tx)?,
        )
    };
    let mut after = 0;
    let mut counts = GameCounts::new();
    let mut admitted = 0;
    while after < through {
        ensure!(!stopped(), optional_read::Unavailable);
        ensure!(*archive_pages > 0, optional_read::Unavailable);
        *archive_pages -= 1;
        let tx = db.transaction()?;
        let page = games::coverage_archive_page(&tx, after, through)?;
        after = page.last().map_or(through, |game| game.ordinal);
        for row in page {
            if row.color != scan.color {
                continue;
            }
            let Some(day) = games::pattern_day(&tx, &row.id)? else {
                continue;
            };
            if day < floor || day > captured.day {
                continue;
            }
            ensure!(
                admitted < 32_768,
                "Games coverage exceeds its recent archive limit"
            );
            admitted += 1;
            let (game, color) = games::book_game(&tx, &row.id)?;
            ensure!(color == learner, catalog::Stale);
            counts.observe(
                row.id,
                &game,
                &anchor,
                &replies,
                &stopped,
            )?;
        }
    }
    Ok(counts)
}

/// The archive reader supplies only games in the requested time window. The
/// captured Openings facts are shared by every game in this scope.
pub(super) struct GameCounts {
    reached_anchor: u64,
    by_position: BTreeMap<String, ArchiveGap>,
    proof_steps: usize,
}

struct ArchiveGap {
    suffix: Vec<String>,
    encounters: BTreeSet<String>,
    proof: Option<BTreeSet<String>>,
}

fn extend_proof(proof: &mut Option<BTreeSet<String>>, positions: impl IntoIterator<Item = String>) {
    let Some(known) = proof else { return };
    for position in positions {
        known.insert(position);
        if known.len() > MAX_ROW_PROOF_POSITIONS {
            *proof = None;
            return;
        }
    }
}

impl GameCounts {
    pub(super) fn new() -> Self {
        Self {
            reached_anchor: 0,
            by_position: BTreeMap::new(),
            proof_steps: MAX_ARCHIVE_PROOF_STEPS,
        }
    }

    pub(super) fn observe(
        &mut self,
        game_id: String,
        game: &crate::game_ir::Mainline,
        anchor: &CoverageAnchor,
        replies: &BTreeMap<String, Option<String>>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        let occurrence = game_opening_review::coverage_encounter(
            game,
            anchor,
            |position| match replies.get(position) {
                None => CoverageReply::Missing,
                Some(Some(reply)) => CoverageReply::Authored(reply),
                Some(None) => CoverageReply::Unresolved,
            },
            stopped,
        )?;
        match occurrence {
            CoverageEncounter::OutsideScope => {}
            CoverageEncounter::Reached => self.reached_anchor += 1,
            CoverageEncounter::Gap {
                position,
                suffix,
                traversed,
            } => {
                self.reached_anchor += 1;
                let gap = self
                    .by_position
                    .entry(position)
                    .or_insert_with(|| ArchiveGap {
                        suffix,
                        encounters: BTreeSet::new(),
                        proof: Some(BTreeSet::new()),
                    });
                gap.encounters.insert(game_id);
                if let Some(remaining) = self.proof_steps.checked_sub(traversed.len()) {
                    self.proof_steps = remaining;
                    extend_proof(&mut gap.proof, traversed);
                } else {
                    gap.proof = None;
                }
            }
        }
        Ok(())
    }
}

fn forecast_proof(
    anchor: &pgn_reader::shakmaty::Chess,
    gap: &super::Gap,
    target: &str,
    proof: &mut Option<BTreeSet<String>>,
) -> Result<()> {
    for suffix in std::iter::once(&gap.moves).chain(&gap.alternate_routes) {
        if proof.is_none() {
            break;
        }
        ensure!(suffix.len() <= super::MAX_PATH, optional_read::Unavailable);
        let mut board = anchor.clone();
        for movement in suffix {
            extend_proof(proof, [chess::position_id(&board)]);
            let legal = chess::parse_move(&board, movement)?;
            board.play_unchecked(legal);
        }
        ensure!(
            chess::position_id(&board) == target,
            optional_read::Unavailable
        );
    }
    Ok(())
}

/// One source scope joins model and Games evidence without requiring either
/// optional source to furnish an answer.
pub(super) fn scope_gaps(
    scan: &super::Scan,
    scope: &str,
    anchor_line: &str,
    reply_revision: i64,
    forecast: Option<&super::Forecast>,
    games: Option<GameCounts>,
) -> Result<Vec<ScopeGap>> {
    let mut model = BTreeMap::new();
    if let Some(forecast) = forecast {
        for gap in &forecast.gaps {
            let position = chess::position_id(&chess::position(&gap.fen)?);
            model.insert(position, gap);
        }
    }
    let positions = model
        .keys()
        .chain(games.iter().flat_map(|games| games.by_position.keys()))
        .cloned()
        .collect::<BTreeSet<_>>();
    let complete_forecast = forecast.is_some_and(|forecast| forecast.unresolved <= 0.000_000_01);
    let anchor = chess::board_at(&scan.route, scan.route.moves.len())?;
    positions
        .into_iter()
        .map(|position| -> Result<ScopeGap> {
            let prediction = model.get(&position).copied();
            let observed = games
                .as_ref()
                .and_then(|games| games.by_position.get(&position));
            let suffix = prediction
                .map(|gap| &gap.moves)
                .or(observed.map(|gap| &gap.suffix))
                .context("Missing contributing route")?;
            let mut lead_in = scan.route.clone();
            lead_in.moves.extend_from_slice(suffix);
            let mut proof = observed.map_or_else(|| Some(BTreeSet::new()), |gap| gap.proof.clone());
            if let Some(gap) = prediction {
                if forecast_proof(&anchor, gap, &position, &mut proof).is_err() {
                    proof = None;
                }
            }
            Ok(ScopeGap {
                lead_in,
                position,
                repertoire: scan.repertoire.clone(),
                color: scan.color.clone(),
                scope: scope.into(),
                reply_revision,
                anchor_plies: scan.route.moves.len(),
                anchor_line: anchor_line.into(),
                proof,
                maia: prediction
                    .map(|gap| gap.probability)
                    .or_else(|| complete_forecast.then_some(0.0)),
                games: games.as_ref().map_or(GameEvidence::Unavailable, |games| {
                    GameEvidence::Complete {
                        reached_anchor: games.reached_anchor,
                        encounters: observed
                            .map(|gap| gap.encounters.clone())
                            .unwrap_or_default(),
                    }
                }),
            })
        })
        .collect()
}

pub(super) enum GameEvidence {
    Complete {
        reached_anchor: u64,
        encounters: BTreeSet<String>,
    },
    Unavailable,
}

pub(super) struct ScopeGap {
    pub position: String,
    pub repertoire: String,
    pub color: String,
    pub scope: String,
    pub reply_revision: i64,
    pub anchor_plies: usize,
    pub anchor_line: String,
    pub lead_in: Route,
    proof: Option<BTreeSet<String>>,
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
    #[serde(default)]
    proof: Option<BTreeSet<String>>,
}

impl RankedGap {
    fn public(&self) -> Value {
        json!({"position":self.position,"color":self.color,"score":self.score,"maia":self.maia,
            "encounters":self.encounters,"reached_anchor":self.reached_anchor,"distinct_games":self.distinct_games,
            "provisional":self.provisional,"ranking_repertoire":self.ranking_repertoire,"owners":self.owners})
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Owner {
    repertoire: String,
    reply_revision: i64,
    anchor_plies: usize,
    #[serde(default)]
    anchor_line: String,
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
            db.progress_handler(
                1000,
                Some(move || Instant::now() >= deadline || *stop.borrow()),
            );
            let tx = db.transaction()?;
            let captured = basis(&tx)?;
            ensure!(captured.dataset == expected_dataset, db::DatasetMismatch);
            let scopes = scopes(&tx, &captured.dataset, &|| Instant::now() >= deadline)?;
            Ok((captured, scopes))
        })
        .await??
    };
    let encoded_basis = serde_json::to_string(&captured)?;
    reclaim(&writer, deadline).await?;
    let generation = format!("{:032x}", rand::random::<u128>());
    let captured = std::sync::Arc::new(captured);
    let mut gaps = Vec::new();
    let mut summary = Vec::new();
    let mut archive_pages = MAX_ARCHIVE_PAGES;
    let mut proof_positions = MAX_PREPARATION_PROOF_POSITIONS;
    for scope in scopes {
        ensure!(!stopped(), optional_read::Unavailable);
        let id = super::base_report_id(&captured.dataset, scope.revision, &scope.scan)?;
        let games_path = path.clone();
        let games_scope = scope.scan.clone();
        let games_basis = captured.clone();
        let games_shutdown = shutdown.clone();
        let games = tokio::task::spawn_blocking(move || {
            let result = game_counts(
                &games_path,
                &games_scope,
                &games_basis,
                deadline,
                &games_shutdown,
                &mut archive_pages,
            );
            (result, archive_pages)
        });
        let report = tokio::time::timeout_at(
            deadline.into(),
            super::scan::prepare(
                path.clone(),
                writer.clone(),
                shutdown.clone(),
                scope.scan.clone(),
            ),
        )
        .await
        .ok()
        .and_then(Result::ok);
        let (games, remaining_pages) = games.await?;
        archive_pages = remaining_pages;
        let games = games.ok();
        let forecast = if let Some(report) = report.filter(|report| report == &id) {
            let forecast_path = path.clone();
            tokio::task::spawn_blocking(move || read_forecast(&forecast_path, &report))
                .await?
                .ok()
        } else {
            None
        };
        ensure!(!stopped(), optional_read::Unavailable);
        ensure!(
            forecast.is_some() || games.is_some(),
            optional_read::Unavailable
        );
        let mass = forecast.as_ref().map(|forecast| {
            json!({
                "authored":forecast.paths.iter().map(|(_, mass)| mass).sum::<f64>(),
                "open":forecast.gaps.iter().map(|gap| gap.probability).sum::<f64>(),
                "ended":forecast.ended,"unresolved":forecast.unresolved
            })
        });
        summary.push(json!({
            "repertoire":scope.scan.repertoire,"color":scope.scan.color,
            "anchor":scope.scan.route,"maia":mass,
            "games":games.as_ref().map(|counts| counts.reached_anchor)
        }));
        let mut scope_rows = scope_gaps(
            &scope.scan,
            &id,
            &scope.anchor_line,
            scope.revision,
            forecast.as_ref(),
            games,
        )?;
        for row in &mut scope_rows {
            if let Some(proof) = &row.proof {
                if let Some(remaining) = proof_positions.checked_sub(proof.len()) {
                    proof_positions = remaining;
                } else {
                    row.proof = None;
                }
            }
        }
        gaps.extend(scope_rows);
        ensure!(
            gaps.len() <= MAX_ROWS,
            "Priority gap projection exceeds its row budget"
        );
    }
    let rows = tokio::task::spawn_blocking(move || rank(gaps)).await??;
    let key = generation.clone();
    writer
        .optional_until(
            deadline.min(Instant::now() + Duration::from_secs(2)),
            move |db| {
                db.execute(
                    "INSERT INTO priority_gap_stage(generation) VALUES(?1)",
                    [&key],
                )?;
                Ok(())
            },
        )
        .await?;
    let mut encoded_bytes = 0usize;
    for (batch, chunk) in rows.chunks(96).enumerate() {
        let entries = chunk
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()?;
        encoded_bytes += entries.iter().map(String::len).sum::<usize>();
        ensure!(
            encoded_bytes <= MAX_OUTPUT_BYTES,
            "Priority gap projection exceeds its byte budget"
        );
        let key = generation.clone();
        writer.optional_until(deadline.min(Instant::now() + Duration::from_secs(2)), move |db| {
            let tx = db.transaction()?;
            let next = batch * 96 + entries.len();
            ensure!(tx.execute(
                "UPDATE priority_gap_stage SET next_ordinal=?2 WHERE generation=?1 AND next_ordinal=?3 AND published=0",
                (&key, next, batch * 96),
            )? == 1, catalog::Stale);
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
        ensure!(tx.execute(
            "UPDATE priority_gap_stage SET published=1 WHERE generation=?1 AND next_ordinal=?2 AND published=0",
            (&generation, total),
        )? == 1, catalog::Stale);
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
    db: &Connection,
    generation: &str,
    ordinal: usize,
    repertoire: &str,
) -> Result<(super::Scan, i64, super::Gap)> {
    selected_owner(db, published_gap(db, generation, ordinal)?, repertoire)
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
) -> Result<(super::Scan, i64, super::Gap)> {
    let owner = row
        .owners
        .into_iter()
        .find(|owner| owner.repertoire == repertoire)
        .ok_or(catalog::Stale)?;
    let revision = super::revision(db, repertoire)?;
    ensure!(
        catalog::has_coverage_anchor(
            db,
            repertoire,
            &row.color,
            &owner.anchor_line,
            &owner.lead_in,
            owner.anchor_plies,
        )?,
        catalog::Stale
    );
    if revision != owner.reply_revision {
        ensure!(
            follows_published_replies(
                db,
                repertoire,
                &row.color,
                &owner.lead_in,
                owner.anchor_plies,
                &|| false,
            )?,
            catalog::Stale
        );
    }
    let board = chess::board_at(&owner.lead_in, owner.lead_in.moves.len())?;
    ensure!(
        chess::color_name(board.turn()) == row.color
            && chess::within_learner_horizon(&board, board.turn(), HORIZON)
            && chess::position_id(&board) == row.position,
        catalog::Stale
    );
    ensure!(
        catalog::current_opening_reply(db, repertoire, &row.position)?.is_none(),
        catalog::Stale
    );
    Ok((
        super::Scan {
            repertoire: repertoire.into(),
            color: row.color,
            variant: None,
            dataset: None,
            route: owner.lead_in,
            through: HORIZON,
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

fn row_withheld(
    gap: &RankedGap,
    protected: &[String],
    check: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    if protected.is_empty() {
        return Ok(false);
    }
    let Some(proof) = &gap.proof else { return Ok(true) };
    if protected.contains(&gap.position) || protected.iter().any(|position| proof.contains(position)) {
        return Ok(true);
    }
    for owner in &gap.owners {
        if chess::route_crosses_positions(&owner.lead_in, protected, check)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn inspect(
    path: PathBuf,
    address: Address,
    withheld: super::WithheldPositions,
) -> ViewResult {
    optional_read::read_until(optional_read::Reader::CoverageGaps, path, move |db, stopped| {
        let tx = db.transaction()?;
        db::check_dataset(&tx, &address.dataset)?;
        let gap = published_gap(&tx, &address.generation, address.ordinal)?;
        let protected = withheld(&tx)?;
        let check = || { ensure!(!stopped(), optional_read::Unavailable); Ok(()) };
        if row_withheld(&gap, &protected, &check)? {
            return Ok(json!({"status":"withheld"}));
        }
        let position = gap.position.clone();
        let (scan, _, _) = selected_owner(&tx, gap, &address.repertoire)?;
        Ok(json!({"status":"ready","route":scan.route,"color":scan.color,"position":position,
            "disclosure_basis":crate::opening_disclosure::basis(&protected),
            "dataset":address.dataset,"generation":address.generation,"ordinal":address.ordinal,"repertoire":address.repertoire}))
    }).await.map(crate::json_view::json_view).map_err(ApiError)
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
        let input_version = chess::id(&["priority-gap-input-v1", &encoded_basis]);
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
                "dataset":current.dataset,"input_version":input_version,"refreshing":running}));
        };
        if page.generation.as_ref().is_some_and(|requested| requested != &generation) {
            return Ok(json!({"status":"changed","dataset":current.dataset}));
        }
        let protected = withheld(&tx)?;
        let check = || { ensure!(!stopped(), optional_read::Unavailable); Ok(()) };
        let mut query = tx.prepare("SELECT payload FROM priority_gap_row WHERE generation=?1 AND ordinal>=?2 ORDER BY ordinal LIMIT 30")?;
        let mut rows = query.query((&generation, page.offset))?;
        let mut gaps = Vec::new();
        while let Some(row) = rows.next()? {
            let mut gap: RankedGap = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            if row_withheld(&gap, &protected, &check)? {
                gaps.push(json!({"withheld":true}));
                continue;
            }
            let mut displayed = BTreeSet::new();
            gap.owners.retain(|owner| displayed.insert(owner.repertoire.clone()));
            gaps.push(gap.public());
        }
        let mut summary: Vec<Value> = serde_json::from_str(&summary)?;
        ensure!(summary.len() <= MAX_SCOPES, optional_read::Unavailable);
        for scope in &mut summary {
            let repertoire = scope["repertoire"].as_str().context("Missing scope repertoire")?;
            let color = scope["color"].as_str().context("Missing scope color")?;
            scope["name"] = json!(catalog::repertoire_label(&tx, repertoire, color)?.unwrap_or_default());
            let route = serde_json::from_value(scope["anchor"].clone())?;
            if chess::route_crosses_positions(&route, &protected, &check)? {
                scope["anchor"] = Value::Null;
            }
        }
        Ok(json!({"status":"ready","dataset":current.dataset,"generation":generation,
            "disclosure_basis":crate::opening_disclosure::basis(&protected),
            "input_version":input_version,"refreshing":running,"stale":prepared_basis != encoded_basis,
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
        ensure!(
            gap.maia.is_none_or(|p| (0.0..=1.0).contains(&p)),
            "Invalid Maia probability"
        );
        let (count, exposure) = match &gap.games {
            GameEvidence::Complete {
                reached_anchor,
                encounters,
            } => {
                let count = encounters.len() as u64;
                ensure!(
                    count <= *reached_anchor,
                    "Gap encounters exceed anchor exposure"
                );
                (Some(count), Some(*reached_anchor))
            }
            GameEvidence::Unavailable => (None, None),
        };
        if let Some(rank) = score(gap.maia, count, exposure) {
            groups
                .entry((gap.color.clone(), gap.position.clone()))
                .or_default()
                .push((gap, rank, count, exposure));
        }
    }
    let mut rows = Vec::with_capacity(groups.len());
    for ((color, position), mut scopes) in groups {
        scopes.sort_by(|a, b| {
            compare((b.1, b.2, b.0.maia), (a.1, a.2, a.0.maia))
                .then_with(|| a.0.repertoire.cmp(&b.0.repertoire))
                .then_with(|| a.0.scope.cmp(&b.0.scope))
        });
        let (first, score, encounters, reached_anchor) = &scopes[0];
        let all_games_ready = scopes.iter().all(|(_, _, count, _)| count.is_some());
        let distinct_games = all_games_ready.then(|| {
            scopes
                .iter()
                .flat_map(|(scope, _, _, _)| {
                    match &scope.games {
                        GameEvidence::Complete { encounters, .. } => Some(encounters.iter()),
                        GameEvidence::Unavailable => None,
                    }
                    .into_iter()
                    .flatten()
                })
                .collect::<BTreeSet<_>>()
                .len() as u64
        });
        let mut row = RankedGap {
            position,
            color,
            score: *score,
            maia: first.maia,
            encounters: *encounters,
            reached_anchor: *reached_anchor,
            distinct_games,
            provisional: scopes
                .iter()
                .any(|(scope, _, count, _)| scope.maia.is_none() || count.is_none()),
            ranking_repertoire: first.repertoire.clone(),
            owners: Vec::new(),
            proof: Some(BTreeSet::new()),
        };
        // Every contributing route is needed to authorize the combined evidence.
        for (scope, _, _, _) in scopes {
            if let Some(proof) = scope.proof {
                extend_proof(&mut row.proof, proof);
            } else {
                row.proof = None;
            }
            row.owners.push(Owner {
                repertoire: scope.repertoire,
                reply_revision: scope.reply_revision,
                anchor_plies: scope.anchor_plies,
                anchor_line: scope.anchor_line,
                lead_in: scope.lead_in,
            });
        }
        rows.push(row);
    }
    rows.sort_by(|a, b| {
        compare(
            (b.score, b.encounters, b.maia),
            (a.score, a.encounters, a.maia),
        )
        .then_with(|| a.position.cmp(&b.position))
        .then_with(|| a.color.cmp(&b.color))
    });
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(db: &Connection, opponent: &str, moves: &str, day: chrono::NaiveDate) -> Result<()> {
        archive_for(db, Color::White, opponent, moves, day)
    }

    fn archive_for(
        db: &Connection,
        learner: Color,
        opponent: &str,
        moves: &str,
        day: chrono::NaiveDate,
    ) -> Result<()> {
        let (white, black) = if learner == Color::White {
            ("Learner", opponent)
        } else {
            (opponent, "Learner")
        };
        let pgn = format!(
            "[White \"{white}\"]\n[Black \"{black}\"]\n[Date \"{}\"]\n[Result \"1-0\"]\n\n{moves} 1-0",
            day.format("%Y.%m.%d")
        );
        let game = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
        ensure!(
            matches!(games::accept_game(db, &game)?, games::Acceptance::Added(_)),
            "Duplicate fixture"
        );
        Ok(())
    }

    #[test]
    fn actual_archive_encounters_change_order_and_share_exact_position_identity() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("priority.sqlite");
        let c = Database::init(&path)?;
        let repertoire = catalog::save_opening(
            &c,
            &catalog::OpeningInput {
                name: "Italian".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4")?.main,
            },
            None,
        )?;
        let start = Route {
            fen: chess::fen(&chess::position("")?),
            moves: vec![],
        };
        let scan = super::super::Scan {
            repertoire: repertoire.clone(),
            color: "white".into(),
            variant: None,
            dataset: None,
            route: start,
            through: 10,
        };
        let make_gap = |pgn: &str, probability: f64| -> Result<super::super::Gap> {
            let route = chess::parse_gap_pgn(pgn)?.main;
            let fen = chess::fen(&chess::board_at(&route, route.moves.len())?);
            Ok(super::super::Gap {
                fen,
                moves: route.moves,
                alternate_routes: vec![],
                variant_owned: false,
                probability,
            })
        };
        let weaker = make_gap("1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6", 0.10)?;
        let stronger = make_gap("1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5", 0.20)?;
        let stronger_id = chess::position_id(&chess::position(&stronger.fen)?);
        let weaker_id = chess::position_id(&chess::position(&weaker.fen)?);
        let forecast = super::super::Forecast {
            model: super::super::ForecastModel::Maia3,
            gaps: vec![stronger, weaker],
            reach: Default::default(),
            paths: vec![],
            ended: 0.7,
            conflict: 0.0,
            unresolved: 0.0,
        };
        let revision = super::super::revision(&c, &repertoire)?;
        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        let run = || -> Result<Vec<RankedGap>> {
            let snapshot = basis(&c)?;
            let mut archive_pages = MAX_ARCHIVE_PAGES;
            let games = game_counts(
                &path,
                &scan,
                &snapshot,
                Instant::now() + Duration::from_secs(10),
                &shutdown,
                &mut archive_pages,
            )?;
            let mut scopes = scope_gaps(
                &scan,
                "italian",
                &repertoire,
                revision,
                Some(&forecast),
                Some(games),
            )?;
            let mut second = scan.clone();
            second.repertoire = "other owner".into();
            let shared = game_counts(
                &path,
                &scan,
                &snapshot,
                Instant::now() + Duration::from_secs(10),
                &shutdown,
                &mut archive_pages,
            )?;
            scopes.extend(scope_gaps(
                &second,
                "other",
                &repertoire,
                revision,
                Some(&forecast),
                Some(shared),
            )?);
            rank(scopes)
        };
        assert_eq!(run()?[0].position, stronger_id);
        let today = chrono::Local::now().date_naive();
        archive(&c, "One", "1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6 4. d3", today)?;
        archive(&c, "Two", "1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6 4. Ng5", today)?;
        archive(&c, "Three", "1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6 4. O-O", today)?;
        archive(
            &c,
            "Old",
            "1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. b4",
            today - chrono::Days::new(30),
        )?;
        archive(&c, "Deviation", "1. e4 e5 2. Nc3 Nc6 3. Bc4", today)?;
        let ranked = run()?;
        assert_eq!(ranked[0].position, weaker_id);
        assert_eq!(ranked[0].encounters, Some(3));
        assert_eq!(ranked[0].reached_anchor, Some(4));
        assert_eq!(ranked[0].distinct_games, Some(3));
        assert_eq!(ranked[0].owners.len(), 2);
        assert_eq!(ranked[1].encounters, Some(0));
        let revision = games::coverage_archive_revision(&c)?;
        c.execute("UPDATE games SET white='New label', source_url='https://example.invalid' WHERE ordinal=1", [])?;
        assert_eq!(games::coverage_archive_revision(&c)?, revision);
        assert_eq!(run()?[0].position, weaker_id);
        Ok(())
    }

    #[test]
    fn archive_counts_follow_the_active_reply_alongside_a_retained_hold() -> Result<()> {
        use crate::opening_catalog;

        for held_first in [false, true] {
            let folder = tempfile::tempdir()?;
            let path = folder.path().join("retained-replies.sqlite");
            let db = Database::init(&path)?;
            let plan = |pgn| {
                catalog::prepare_opening(&catalog::OpeningInput {
                    name: "Queen's gambit".into(),
                    color: "white".into(),
                    start_at: 0,
                    route: chess::parse_gap_pgn(pgn)?.main,
                })
            };
            let repertoire = catalog::apply_opening(&db, &plan("1. e4")?, None, true)?;
            let replacement = plan("1. d4")?;
            let retained = plan("1. c4")?;
            let generation = opening_catalog::reserve(&db, &repertoire, "white")?;
            for held in [held_first, !held_first] {
                let reply = if held { &retained } else { &replacement };
                let card = opening_catalog::stage_reply_payload(
                    &db,
                    &repertoire,
                    "Reply",
                    "white",
                    &reply.cards[0],
                )?;
                db.execute("UPDATE cards SET quarantined=1 WHERE id=?1", [&card])?;
                if held {
                    opening_catalog::stage_reply(
                        &db,
                        &repertoire,
                        "white",
                        generation,
                        &card,
                        None,
                    )?;
                } else {
                    let line =
                        opening_catalog::stage_route(&db, &repertoire, "white", generation, reply)?;
                    opening_catalog::stage_line_card(&db, &line, &card)?;
                    opening_catalog::stage_replacement_reply(
                        &db,
                        &repertoire,
                        "white",
                        generation,
                        &card,
                        "Chosen reply",
                        None,
                    )?;
                }
            }
            let publish = |old, new| {
                opening_catalog::publish(
                    &db,
                    &repertoire,
                    "white",
                    old,
                    new,
                    crate::opening_replacement::revision(&db, &repertoire)?,
                    opening_catalog::reply_revision(&db, &repertoire)?,
                )
            };
            assert!(publish(0, generation)?);
            db.pragma_update(None, "reverse_unordered_selects", held_first)?;
            let published = catalog::coverage_replies(&db, &repertoire, "white", &|| false)?;
            assert_eq!(
                published[&replacement.cards[0].position].as_deref(),
                Some("d2d4")
            );

            let today = chrono::Local::now().date_naive();
            archive(&db, "Followed the active reply", "1. d4 d5 2. c4", today)?;
            archive(&db, "Played the held reply", "1. c4 e5 2. Nc3", today)?;
            let gap_route = chess::parse_gap_pgn("1. d4 d5")?.main;
            let gap = chess::position_id(&chess::board_at(&gap_route, gap_route.moves.len())?);
            let scan = super::super::Scan {
                repertoire: repertoire.clone(),
                color: "white".into(),
                variant: None,
                dataset: None,
                route: Route {
                    fen: gap_route.fen,
                    moves: vec![],
                },
                through: 10,
            };
            let (_stop, shutdown) = tokio::sync::watch::channel(false);
            let counts = || {
                let mut pages = MAX_ARCHIVE_PAGES;
                game_counts(
                    &path,
                    &scan,
                    &basis(&db)?,
                    Instant::now() + Duration::from_secs(5),
                    &shutdown,
                    &mut pages,
                )
            };
            let with_active = counts()?;
            assert_eq!(with_active.reached_anchor, 2);
            assert_eq!(
                with_active.by_position.keys().collect::<Vec<_>>(),
                vec![&gap]
            );
            assert_eq!(with_active.by_position[&gap].encounters.len(), 1);

            let held_only = opening_catalog::reserve(&db, &repertoire, "white")?;
            let held = opening_catalog::stage_reply_payload(
                &db,
                &repertoire,
                "Reply",
                "white",
                &retained.cards[0],
            )?;
            opening_catalog::stage_reply(&db, &repertoire, "white", held_only, &held, None)?;
            assert!(publish(generation, held_only)?);
            let only_held = counts()?;
            assert_eq!(only_held.reached_anchor, 2);
            assert!(only_held.by_position.is_empty());
        }
        Ok(())
    }

    #[test]
    fn archive_counts_reject_truncated_duplicate_held_rows() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("oversize-replies.sqlite");
        let db = Database::init(&path)?;
        let root = chess::position("")?;
        let position = chess::position_id(&root);
        let scan = super::super::Scan {
            repertoire: "held repertoire".into(),
            color: "white".into(),
            variant: None,
            dataset: None,
            route: Route {
                fen: chess::fen(&root),
                moves: vec![],
            },
            through: 10,
        };
        let insert = |first, last| -> Result<()> {
            db.execute(
                "WITH RECURSIVE copies(i) AS (
                    SELECT ?1 UNION ALL SELECT i+1 FROM copies WHERE i<?2
                 )
                 INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,quarantined)
                 SELECT 'held-'||i,'opening','Held','white',?3,?4,'[]',?5,1 FROM copies",
                (first, last, &scan.route.fen, &position, &scan.repertoire),
            )?;
            Ok(())
        };
        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        let counts = || {
            let mut pages = MAX_ARCHIVE_PAGES;
            game_counts(
                &path,
                &scan,
                &basis(&db)?,
                Instant::now() + Duration::from_secs(5),
                &shutdown,
                &mut pages,
            )
        };
        archive(
            &db,
            "Opponent",
            "1. d4 d5 2. c4",
            chrono::Local::now().date_naive(),
        )?;
        insert(1, 16_384)?;
        let complete = counts()?;
        assert_eq!(complete.reached_anchor, 1);
        assert!(complete.by_position.is_empty());
        insert(16_385, 16_385)?;
        let Err(error) = counts() else {
            panic!("Accepted a truncated publication")
        };
        assert!(error.is::<optional_read::Unavailable>(), "{error:#}");
        Ok(())
    }

    #[test]
    fn archives_ending_at_the_authored_anchor_add_exposure_without_a_gap() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("anchor-exposure.sqlite");
        let db = Database::init(&path)?;
        let anchor = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Queen's gambit".into(),
                color: "white".into(),
                start_at: 2,
                route: chess::parse_gap_pgn("1. d4 d5 2. c4")?.main,
            },
            None,
        )?;
        let today = chrono::Local::now().date_naive();
        archive(&db, "Continued", "1. d4 d5 2. c4 e6 3. Nc3", today)?;
        archive(&db, "Outside scope", "1. d4 Nf6", today)?;
        let target = chess::parse_gap_pgn("1. d4 d5 2. c4 e6")?.main;
        let position = chess::position_id(&chess::board_at(&target, target.moves.len())?);
        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        let report = || -> Result<RankedGap> {
            let captured = basis(&db)?;
            let mut scopes = scopes(&db, &captured.dataset, &|| false)?;
            assert_eq!(scopes.len(), 1);
            let scope = scopes.pop().unwrap();
            assert_eq!(scope.anchor_line, anchor);
            let mut archive_pages = MAX_ARCHIVE_PAGES;
            let counts = game_counts(
                &path,
                &scope.scan,
                &captured,
                Instant::now() + Duration::from_secs(5),
                &shutdown,
                &mut archive_pages,
            )?;
            let mut rows = rank(scope_gaps(
                &scope.scan,
                &anchor,
                &anchor,
                scope.revision,
                None,
                Some(counts),
            )?)?;
            assert_eq!(rows.len(), 1);
            let row = rows.pop().unwrap();
            assert_eq!(row.position, position);
            assert_eq!(row.encounters, Some(1));
            Ok(row)
        };
        let only_played = report()?;
        assert_eq!(
            (only_played.reached_anchor, only_played.score),
            (Some(1), 1.0)
        );
        archive(&db, "Ended at gap", "1. d4 d5 2. c4 e6", today)?;
        let without_terminal_anchor = report()?;
        assert_eq!(
            (
                without_terminal_anchor.reached_anchor,
                without_terminal_anchor.score
            ),
            (Some(2), 0.5)
        );
        archive(&db, "Ended at anchor", "1. d4 d5", today)?;
        let with_terminal_anchor = report()?;
        assert_eq!(
            (
                with_terminal_anchor.reached_anchor,
                with_terminal_anchor.score
            ),
            (Some(3), 1.0 / 3.0)
        );
        Ok(())
    }

    #[test]
    fn authored_starts_through_learner_deviations_keep_independent_archive_scopes() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("authored-scopes.sqlite");
        let mut db = Database::init(&path)?;
        let author = |name: &str, pgn, start_at, repertoire| -> Result<String> {
            catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: name.into(),
                    color: "white".into(),
                    start_at,
                    route: chess::parse_gap_pgn(pgn)?.main,
                },
                repertoire,
            )
        };
        let base = author("From the start", "1. e4", 0, None)?;
        let reachable = author("King's pawn", "1. e4 e5 2. Nf3", 2, Some(&base))?;
        let independent = author("Queen's gambit", "1. d4 d5 2. c4", 2, Some(&base))?;
        let today = chrono::Local::now().date_naive();
        archive(
            &db,
            "King's pawn opponent",
            "1. e4 e5 2. Nf3 Nc6 3. Bb5",
            today,
        )?;
        archive(
            &db,
            "Queen's gambit opponent",
            "1. d4 d5 2. c4 e6 3. Nc3",
            today,
        )?;

        let tx = db.transaction()?;
        let captured = basis(&tx)?;
        let scopes = scopes(&tx, &captured.dataset, &|| false)?;
        tx.commit()?;
        assert!(scopes.iter().all(|scope| scope.anchor_line != reachable));
        assert_eq!(
            scopes
                .iter()
                .map(|scope| scope.anchor_line.as_str())
                .collect::<Vec<_>>(),
            [base, independent]
        );
        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        let mut archive_pages = MAX_ARCHIVE_PAGES;
        let mut gaps = Vec::new();
        for scope in scopes {
            let counts = game_counts(
                &path,
                &scope.scan,
                &captured,
                Instant::now() + Duration::from_secs(5),
                &shutdown,
                &mut archive_pages,
            )?;
            gaps.extend(scope_gaps(
                &scope.scan,
                &scope.anchor_line,
                &scope.anchor_line,
                scope.revision,
                None,
                Some(counts),
            )?);
        }
        let ranked = rank(gaps)?;
        let expected = |pgn| -> Result<String> {
            let route = chess::parse_gap_pgn(pgn)?.main;
            Ok(chess::position_id(&chess::board_at(
                &route,
                route.moves.len(),
            )?))
        };
        assert_eq!(ranked.len(), 2);
        let queen = expected("1. d4 d5 2. c4 e6")?;
        let king = expected("1. e4 e5 2. Nf3 Nc6")?;
        assert_eq!(
            (
                &ranked[0].position,
                ranked[0].encounters,
                ranked[0].reached_anchor
            ),
            (&queen, Some(1), Some(1))
        );
        assert_eq!(
            (
                &ranked[1].position,
                ranked[1].encounters,
                ranked[1].reached_anchor
            ),
            (&king, Some(1), Some(2))
        );
        Ok(())
    }

    #[test]
    fn archive_horizon_uses_the_authored_clock_at_the_matching_position() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("authored-horizon.sqlite");
        let db = Database::init(&path)?;
        let today = chrono::Local::now().date_naive();
        archive(&db, "Opponent", "1. e4 c5 2. Nf3", today)?;
        let archive_pgn = format!(
            "[White \"Learner\"]\n[Black \"Clock-shifted opponent\"]\n[Date \"{}\"]\n[Result \"1-0\"]\n[SetUp \"1\"]\n[FEN \"rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 40\"]\n\n40. e4 c5 41. Nf3 1-0",
            today.format("%Y.%m.%d"),
        );
        let shifted = games::archive_game(
            chess::parse_pgn(&archive_pgn, false, 1)?.remove(0)?,
            "Learner",
        )?;
        assert!(matches!(
            games::accept_game(&db, &shifted)?,
            games::Acceptance::Added(_)
        ));
        let mut repertoires = Vec::new();
        for fullmove in [9, 10] {
            let route = Route {
                fen: format!("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 {fullmove}"),
                moves: vec!["e2e4".into()],
            };
            let repertoire = catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: format!("White from {fullmove}"),
                    color: "white".into(),
                    start_at: 0,
                    route,
                },
                None,
            )?;
            repertoires.push(repertoire);
        }
        let captured = basis(&db)?;
        let prepared = scopes(&db, &captured.dataset, &|| false)?;
        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        for (repertoire, (fullmove, expected_gaps)) in
            repertoires.into_iter().zip([(9, 1), (10, 0)])
        {
            let scan = &prepared
                .iter()
                .find(|scope| scope.scan.repertoire == repertoire)
                .unwrap()
                .scan;
            assert_eq!(chess::board_at(&scan.route, 0)?.fullmoves().get(), fullmove);
            let mut archive_pages = MAX_ARCHIVE_PAGES;
            let counts = game_counts(
                &path,
                scan,
                &captured,
                Instant::now() + Duration::from_secs(5),
                &shutdown,
                &mut archive_pages,
            )?;
            assert_eq!(counts.reached_anchor, 2, "authored fullmove {fullmove}");
            assert_eq!(
                counts.by_position.len(),
                expected_gaps,
                "authored fullmove {fullmove}"
            );
            if let Some(gap) = counts.by_position.values().next() {
                assert_eq!(gap.suffix, ["e2e4", "c7c5"]);
                assert_eq!(gap.encounters.len(), 2);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn retained_priority_horizon_rejects_fresh_use_and_replays_an_accepted_save() -> Result<()>
    {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("retained-horizon.sqlite");
        let db = Database::init(&path)?;
        let fen = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 10";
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
        let row = rank(vec![ScopeGap {
            position,
            repertoire: repertoire.clone(),
            color: "white".into(),
            scope: "old".into(),
            reply_revision: super::super::revision(&db, &repertoire)?,
            anchor_plies: 0,
            anchor_line: repertoire.clone(),
            lead_in,
            proof: Some(BTreeSet::new()),
            maia: None,
            games: GameEvidence::Complete {
                reached_anchor: 1,
                encounters: BTreeSet::from(["one".into()]),
            },
        }])?
        .pop()
        .unwrap();
        db.execute("INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES('retained',1,1)", [])?;
        db.execute(
            "INSERT INTO priority_gap_row VALUES('retained',0,?1)",
            [serde_json::to_string(&row)?],
        )?;
        let dataset = db::dataset(&db)?;
        let draft = json!({"report":"retained","gap":0,"priority_repertoire":repertoire,
            "pgn":format!("[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n10. e4 c5 11. Nf3 *")});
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
            dataset: dataset.clone(), generation: "retained".into(), ordinal: 0, repertoire: repertoire.clone(),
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

    #[test]
    fn archive_scopes_include_the_tenth_learner_decision_for_either_color() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("horizon.sqlite");
        let db = Database::init(&path)?;
        let prefix = "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4 Nf6 5. O-O Be7 6. Re1 b5 7. Bb3 d6 8. c3 O-O 9. h3 Nb8";
        let played = format!("{prefix} 10. d4 Nbd7 11. a4 Bb7");
        let main = chess::parse_gap_pgn(&played)?.main;
        let today = chrono::Local::now().date_naive();
        archive_for(&db, Color::White, "Black opponent", &played, today)?;
        archive_for(&db, Color::Black, "White opponent", &played, today)?;
        let mut fixtures = Vec::new();
        for (name, color, start_at, pgn, target_ply) in [
            ("White from the start", "white", 0, prefix.to_string(), 18),
            ("Black from the start", "black", 0, prefix.to_string(), 19),
            (
                "Black at the horizon",
                "black",
                18,
                format!("{prefix} 10. a4 Nbd7"),
                19,
            ),
        ] {
            let repertoire = catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: name.into(),
                    color: color.into(),
                    start_at,
                    route: chess::parse_gap_pgn(&pgn)?.main,
                },
                None,
            )?;
            fixtures.push((name, repertoire, start_at, target_ply));
        }
        let captured = basis(&db)?;
        let scopes = scopes(&db, &captured.dataset, &|| false)?;
        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        for (name, repertoire, start_at, target_ply) in fixtures {
            let scan = &scopes
                .iter()
                .find(|scope| scope.scan.repertoire == repertoire)
                .with_context(|| format!("Missing authored scope for {name}"))?
                .scan;
            assert_eq!(scan.route.moves, main.moves[..start_at]);
            let mut archive_pages = MAX_ARCHIVE_PAGES;
            let counts = game_counts(
                &path,
                scan,
                &captured,
                Instant::now() + Duration::from_secs(5),
                &shutdown,
                &mut archive_pages,
            )?;
            assert_eq!(counts.reached_anchor, 1, "{name}");
            let target = chess::position_id(&chess::board_at(&main, target_ply)?);
            assert_eq!(counts.by_position.len(), 1, "{name}");
            let gap = &counts.by_position[&target];
            assert_eq!(gap.suffix, main.moves[start_at..target_ply]);
            assert_eq!(gap.encounters.len(), 1, "{name}");
            assert_eq!(archive_pages, MAX_ARCHIVE_PAGES - 1);
            assert!(
                matches!(game_counts(&path, scan, &captured, Instant::now() + Duration::from_secs(5),
                &shutdown, &mut 0), Err(error) if error.is::<optional_read::Unavailable>())
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn preparation_keeps_the_last_head_when_an_active_scope_loses_both_sources() -> Result<()>
    {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("sources.sqlite");
        let db = Database::init(&path)?;
        let repertoire = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "Italian".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main,
            },
            None,
        )?;
        let dataset = db::dataset(&db)?;
        let scopes = scopes(&db, &dataset, &|| false)?;
        let scope = scopes
            .iter()
            .find(|scope| scope.scan.repertoire == repertoire)
            .unwrap();
        let id = super::super::base_report_id(&dataset, scope.revision, &scope.scan)?;
        // A cached but unreadable forecast fails without starting an external model process.
        db.execute(
            "INSERT INTO coverage_report VALUES(?1,?2,?3,?4,'malformed forecast')",
            (
                &id,
                &repertoire,
                scope.revision,
                serde_json::to_string(&scope.scan)?,
            ),
        )?;
        archive(
            &db,
            "Opponent",
            "1. e4 c5 2. Nf3",
            chrono::Local::now().date_naive(),
        )?;
        let head = || -> Result<Option<(String, usize)>> {
            Ok(db
                .query_row(
                    "SELECT generation,row_count FROM priority_gap_head WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        };
        let writer = writer::Writer::start(Database::open(&path)?, None)?;

        prepare(path.clone(), writer.clone(), dataset.clone()).await?;
        let (generation, total) = head()?.context("Missing Games-backed head")?;
        assert_eq!(total, 1);
        let original = published_gap(&db, &generation, 0)?;
        assert_eq!(original.encounters, Some(1));
        assert!(original.provisional);

        let page = || list(path.clone(), Page {
            dataset: dataset.clone(), offset: 0, generation: None,
        }, |_| Ok(Vec::new()));
        let response = page().await.map_err(|error| error.0)?;
        let before: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 65536).await?)?;
        assert_eq!(before["summary"][0]["name"], "Italian");
        let tx = db.unchecked_transaction()?;
        let rename = catalog::RenameRepertoire {
            dataset: dataset.clone(), request: "a".repeat(32), revision: 0, name: "Italian main line".into(),
        };
        let (renamed, _) = catalog::rename_repertoire_in(&tx, (repertoire.clone(), "white".into(), rename))?;
        assert!(matches!(renamed, catalog::RenameResult::Saved { .. }));
        tx.commit()?;
        let response = page().await.map_err(|error| error.0)?;
        let after: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 65536).await?)?;
        assert_eq!(after["summary"][0]["name"], "Italian main line");
        for key in ["gaps", "generation", "input_version", "stale"] {
            assert_eq!(after[key], before[key]);
        }

        let current_basis: String = db.query_row("SELECT basis FROM priority_gap_head WHERE singleton=1", [], |row| row.get(0))?;
        for missing in ["forecast_input", "archive_input"] {
            let mut old_basis: Value = serde_json::from_str(&current_basis)?;
            old_basis.as_object_mut().unwrap().remove(missing);
            db.execute("UPDATE priority_gap_head SET basis=?1 WHERE singleton=1", [old_basis.to_string()])?;
            let response = page().await.map_err(|error| error.0)?;
            let old: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 65536).await?)?;
            assert_eq!(old["status"], "unavailable");
            assert!(old.get("gaps").is_none());
            assert_eq!(published_gap(&db, &generation, 0)?.position, original.position);
        }
        db.execute("UPDATE priority_gap_head SET basis=?1 WHERE singleton=1", [current_basis])?;

        db.execute("UPDATE games SET game_ir=X'0000000000000000'", [])?;
        let outcome = prepare(path.clone(), writer.clone(), dataset.clone()).await;
        assert_eq!(head()?, Some((generation.clone(), total)));
        assert!(matches!(outcome, Err(error) if error.is::<optional_read::Unavailable>()));
        assert_eq!(
            published_gap(&db, &generation, 0)?.position,
            original.position
        );

        db.execute("DELETE FROM priority_gap_head", [])?;
        assert!(matches!(prepare(path, writer, dataset).await,
            Err(error) if error.is::<optional_read::Unavailable>()));
        assert_eq!(head()?, None);
        Ok(())
    }

    #[tokio::test]
    async fn transposed_archive_and_model_witnesses_withhold_the_combined_gap() -> Result<()> {
        fn unprotected(_: &Connection) -> Result<Vec<String>> {
            Ok(vec![])
        }
        fn protected(_: &Connection) -> Result<Vec<String>> {
            let route = chess::parse_gap_pgn("1. Nf3")?.main;
            Ok(vec![chess::position_id(&chess::board_at(&route, 1)?)])
        }
        async fn body(result: ViewResult) -> Result<Value> {
            let response = result.map_err(|error| error.0)?;
            Ok(serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 65536).await?,
            )?)
        }

        let folder = tempfile::tempdir()?;
        let path = folder.path().join("transposed-witnesses.sqlite");
        let db = Database::init(&path)?;
        let mut base = None;
        for pgn in ["1. g3 d5", "1. Nf3 d5", "1. c4 e5"] {
            let line = catalog::save_opening(
                &db,
                &catalog::OpeningInput {
                    name: "Black repertoire".into(),
                    color: "black".into(),
                    start_at: 0,
                    route: chess::parse_gap_pgn(pgn)?.main,
                },
                base.as_deref(),
            )?;
            base.get_or_insert(line);
        }
        let repertoire = base.unwrap();
        let today = chrono::Local::now().date_naive();
        for (opponent, pgn) in [
            ("First witness", "1. g3 d5 2. Nf3 Nf6"),
            ("Alternate witness", "1. Nf3 d5 2. g3 Nf6"),
            ("Unrelated", "1. c4 e5 2. Nc3 Nc6"),
        ] {
            archive_for(&db, Color::Black, opponent, pgn, today)?;
        }
        let make_gap = |pgn, probability, alternate_routes| -> Result<Value> {
            let route = chess::parse_gap_pgn(pgn)?.main;
            Ok(
                json!({"fen":chess::fen(&chess::board_at(&route, route.moves.len())?),
                "moves":route.moves,"probability":probability,"alternate_routes":alternate_routes}),
            )
        };
        let transposed = make_gap("1. g3 d5 2. Nf3", 0.7, json!([["g1f3", "d7d5", "g2g3"]]))?;
        let unrelated = make_gap("1. c4 e5 2. Nc3", 0.3, json!([]))?;
        let position = chess::position_id(&chess::position(transposed["fen"].as_str().unwrap())?);
        let other_position =
            chess::position_id(&chess::position(unrelated["fen"].as_str().unwrap())?);
        let report = json!({"model":super::super::CURRENT_MODEL,"gaps":[transposed,unrelated],
            "reach":{},"paths":[],"ended":0.,"conflict":0.,"unresolved":0.});
        let dataset = db::dataset(&db)?;
        let scopes = scopes(&db, &dataset, &|| false)?;
        assert_eq!(scopes.len(), 1);
        let scope = &scopes[0];
        let id = super::super::base_report_id(&dataset, scope.revision, &scope.scan)?;
        db.execute(
            "INSERT INTO coverage_report VALUES(?1,?2,?3,?4,'malformed forecast')",
            (
                &id,
                &repertoire,
                scope.revision,
                serde_json::to_string(&scope.scan)?,
            ),
        )?;
        let writer = writer::Writer::start(Database::open(&path)?, None)?;
        let page = || Page {
            dataset: dataset.clone(),
            offset: 0,
            generation: None,
        };
        let mut disclosed = Vec::new();
        for forecast_only in [false, true] {
            if forecast_only {
                db.execute(
                    "UPDATE coverage_report SET report=?2 WHERE id=?1",
                    (&id, report.to_string()),
                )?;
                db.execute("UPDATE games SET game_ir=X'0000000000000000'", [])?;
            }
            prepare(path.clone(), writer.clone(), dataset.clone()).await?;
            let open = body(list(path.clone(), page(), unprotected).await).await?;
            assert_eq!(open["total"], 2);
            let rows = open["gaps"].as_array().unwrap();
            let ordinal = rows
                .iter()
                .position(|row| row["position"] == position)
                .unwrap();
            let other = rows
                .iter()
                .position(|row| row["position"] == other_position)
                .unwrap();
            let row = &rows[ordinal];
            if forecast_only {
                assert_eq!(row["maia"], 0.7);
                assert!(row["encounters"].is_null());
            } else {
                assert_eq!(row["encounters"], 2);
                assert!(row["maia"].is_null());
            }
            assert!(row.get("proof").is_none());
            let hidden = body(list(path.clone(), page(), protected).await).await?;
            assert_eq!(hidden["gaps"][other], rows[other]);
            let address = Address {
                dataset: dataset.clone(),
                generation: open["generation"].as_str().unwrap().into(),
                ordinal,
                repertoire: repertoire.clone(),
            };
            let inspected = body(inspect(path.clone(), address, protected).await).await?;
            disclosed.push((
                forecast_only,
                hidden["gaps"][ordinal]["withheld"].as_bool(),
                inspected["status"].clone(),
            ));
        }
        assert_eq!(
            disclosed,
            [
                (false, Some(true), json!("withheld")),
                (true, Some(true), json!("withheld"))
            ]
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
        let first = save_opening("Knight opening", "1. Nf3 d5 2. d4")?;
        let second = save_opening("Queen's pawn", "1. d4 Nf6 2. Nf3")?;
        let unrelated = save_opening("Sicilian", "1. e4 c5 2. Nc3")?;
        let make_gap = |repertoire: &str, scope: &str, pgn: &str, maia| -> Result<ScopeGap> {
            Ok(ScopeGap {
                position: position_after(pgn)?,
                repertoire: repertoire.into(),
                color: "white".into(),
                scope: scope.into(),
                reply_revision: super::super::revision(&db, repertoire)?,
                anchor_plies: 0,
                anchor_line: repertoire.into(),
                lead_in: chess::parse_gap_pgn(pgn)?.main,
                proof: Some(BTreeSet::new()),
                maia: Some(maia),
                games: GameEvidence::Complete {
                    reached_anchor: 1,
                    encounters: BTreeSet::from([scope.into()]),
                },
            })
        };
        let rows = rank(vec![
            make_gap(&first, "a", "1. Nf3 d5 2. d4 Nf6", 0.9)?,
            make_gap(&second, "b", "1. d4 Nf6 2. Nf3 d5", 0.8)?,
            make_gap(&second, "c", "1. d4 d5 2. Nf3 Nf6", 0.5)?,
            make_gap(&unrelated, "d", "1. e4 c5", 0.2)?,
        ])?;
        assert_eq!(rows.len(), 2);
        db.execute("INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES('snapshot',?1,1)", [rows.len()])?;
        db.execute(
            "INSERT INTO priority_gap_head VALUES(1,'snapshot',?1,'[]',?2)",
            (serde_json::to_string(&captured)?, rows.len()),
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
            repertoire: second.clone(),
        };
        let open = body(list(path.clone(), page(0), unprotected).await).await?;
        assert_eq!(open["gaps"][0]["ranking_repertoire"], first);
        assert_eq!(open["gaps"][0]["owners"].as_array().unwrap().len(), 2);
        assert_eq!(open["gaps"][0]["distinct_games"], 3);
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
        Ok(())
    }

    #[test]
    fn an_old_gap_cannot_use_a_surviving_line_with_a_later_authored_start() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = Database::init(&root.path().join("anchor.sqlite"))?;
        let original = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "From the start".into(),
                color: "white".into(),
                start_at: 0,
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3")?.main,
            },
            None,
        )?;
        let later = catalog::save_opening(
            &db,
            &catalog::OpeningInput {
                name: "After e5".into(),
                color: "white".into(),
                start_at: 2,
                route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bb5")?.main,
            },
            Some(&original),
        )?;
        let route = chess::parse_gap_pgn("1. e4 c5")?.main;
        let position = chess::position_id(&chess::board_at(&route, 2)?);
        let mut rows = rank(vec![ScopeGap {
            position,
            repertoire: original.clone(),
            color: "white".into(),
            scope: "original".into(),
            reply_revision: super::super::revision(&db, &original)?,
            anchor_plies: 0,
            anchor_line: original.clone(),
            lead_in: route,
            proof: Some(BTreeSet::new()),
            maia: Some(0.12),
            games: GameEvidence::Unavailable,
        }])?;
        db.execute(
            "INSERT INTO priority_gap_row VALUES('snapshot',0,?1)",
            [serde_json::to_string(&rows.remove(0))?],
        )?;
        db.execute(
            "INSERT INTO priority_gap_stage(generation,next_ordinal) VALUES('snapshot',1)",
            [],
        )?;
        assert!(
            matches!(selected(&db, "snapshot", 0, &original), Err(error) if error.is::<catalog::Stale>())
        );
        db.execute(
            "UPDATE priority_gap_stage SET published=1 WHERE generation='snapshot'",
            [],
        )?;
        assert!(selected(&db, "snapshot", 0, &original).is_ok());
        db.execute("UPDATE openings SET archived=1 WHERE id=?1", [&original])?;
        assert!(catalog::has_coverage_anchor(
            &db,
            &original,
            "white",
            &later,
            &chess::parse_gap_pgn("1. e4 e5")?.main,
            2
        )?);
        assert!(selected(&db, "snapshot", 0, &original).is_err());
        Ok(())
    }
}
