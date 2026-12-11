//! Published Priority Gaps generations and addressed authoring handoff.
use std::collections::BTreeSet;

use crate::{ApiError, ApiResult, Database, ViewResult, catalog, db, games, optional_read, writer};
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

const MAIA_PRIOR_GAMES: f64 = 20.0;
pub(super) const HORIZON: u32 = 10;
pub(super) const MAX_ROWS: usize = 32_768;
const ARCHIVE_INPUT_VERSION: &str = "combined-standard-horizon-v2";
const MAX_ROW_PROOF_POSITIONS: usize = 128;
const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const WORK_LIMIT: Duration = Duration::from_secs(600);
static PREPARATION: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Clone, Serialize, PartialEq, Eq)]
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

pub(super) fn extend_proof(
    proof: &mut Option<BTreeSet<String>>,
    positions: impl IntoIterator<Item = String>,
) {
    let Some(known) = proof else { return };
    for position in positions {
        known.insert(position);
        if known.len() > MAX_ROW_PROOF_POSITIONS {
            *proof = None;
            return;
        }
    }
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
    combined: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destinations: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authority: Option<AuthoringBasis>,
    #[serde(default)]
    proof: Option<BTreeSet<String>>,
}

impl RankedGap {
    pub(super) fn combined(
        position: String,
        color: String,
        owners: Vec<Owner>,
        maia: Option<f64>,
        encounters: Option<u64>,
        games: Option<u64>,
        proof: Option<BTreeSet<String>>,
    ) -> Self {
        Self {
            position,
            color,
            owners,
            maia,
            encounters,
            reached_anchor: games,
            proof,
            combined: true,
            route: None,
            destination: None,
            destinations: None,
            authority: None,
            distinct_games: encounters,
            ranking_repertoire: String::new(),
            score: score(maia, encounters, games).unwrap_or_default(),
            provisional: maia.is_none() || games.is_none(),
        }
    }

    pub(super) fn with_route(
        mut self,
        route: Route,
        destinations: Vec<usize>,
        destination: Option<String>,
    ) -> Self {
        self.route = Some(route);
        self.destination = destination;
        self.destinations = Some(destinations);
        self
    }

    fn public(&self) -> Value {
        json!({"position":self.position,"color":self.color,"score":self.score,"maia":self.maia,
            "encounters":self.encounters,"reached_anchor":self.reached_anchor,"distinct_games":self.distinct_games,
            "provisional":self.provisional,"combined":self.combined,"ranking_repertoire":self.ranking_repertoire,"owners":self.owners,"route":self.route,"destination":self.destination,"destinations":self.destinations})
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

#[cfg(test)]
impl Owner {
    pub(super) fn combined(repertoire: &str, lead_in: Route) -> Self {
        Self {
            repertoire: repertoire.into(),
            lead_in,
            reply_revision: 0,
            anchor_plies: 0,
            anchor_line: String::new(),
        }
    }
}

async fn prepare(
    path: PathBuf,
    writer: writer::Writer,
    expected_dataset: String,
    nightly: Option<String>,
) -> Result<()> {
    let deadline = Instant::now() + WORK_LIMIT;
    let shutdown = writer.stopping();
    let stopped = || Instant::now() >= deadline || *shutdown.borrow();
    let (captured, sides, through) = {
        let scope_path = path.clone();
        let expected_day = nightly.clone();
        let stop = shutdown.clone();
        tokio::task::spawn_blocking(move || -> Result<_> {
            let mut db = Database::read_with_busy_timeout(&scope_path, Duration::ZERO)?;
            let sql_stop = stop.clone();
            db.progress_handler(
                1000,
                Some(move || Instant::now() >= deadline || *sql_stop.borrow()),
            );
            let tx = db.transaction()?;
            let captured = basis(&tx)?;
            ensure!(captured.dataset == expected_dataset, db::DatasetMismatch);
            ensure!(
                expected_day.is_none_or(|day| captured.day == day),
                catalog::Stale
            );
            let sides =
                super::combined::capture(&tx, &|| Instant::now() >= deadline || *stop.borrow())?;
            Ok((captured, sides, games::pattern_high_water(&tx)?))
        })
        .await??
    };
    let input = serde_json::to_vec(&json!({"combined":sides}))?;
    let encoded_basis = serde_json::to_string(&captured)?;
    let archive_basis = captured.clone();
    let day = captured.day.clone();
    let game_stop = shutdown.clone();
    let archive = tokio::task::spawn_blocking(move || {
        let stopped = || Instant::now() >= deadline || *game_stop.borrow();
        let project = || -> Result<_> {
            let mut db = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
            let sql_stop = game_stop.clone();
            db.progress_handler(
                1000,
                Some(move || Instant::now() >= deadline || *sql_stop.borrow()),
            );
            super::combined::archive(&mut db, &sides, &day, through, &stopped, |db| {
                Ok(basis(db)? == archive_basis)
            })
        };
        let observed = project().ok();
        (sides, observed)
    });
    let wait_until = Instant::now() + Duration::from_secs(180);
    let model = loop {
        match super::scan::model(&input, shutdown.clone(), deadline).await {
            Ok(output) => {
                let parsed = tokio::task::spawn_blocking(move || {
                    super::combined::ModelReport::decode(&output)
                })
                .await?;
                if let Err(error) = &parsed {
                    eprintln!("Priority Gaps Maia report unavailable: {error:#}");
                }
                break parsed.ok();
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
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    _ = stop.changed() => break None,
                }
            }
            Err(error) => {
                eprintln!("Priority Gaps Maia forecast unavailable: {error:#}");
                break None;
            }
        }
    };
    let (sides, archive) = archive.await?;
    let project_stop = shutdown.clone();
    let (mut rows, summary) = tokio::task::spawn_blocking(move || {
        super::combined::projection(sides, model, archive, &|| {
            Instant::now() >= deadline || *project_stop.borrow()
        })
    })
    .await??;
    for row in &mut rows {
        row.authority = Some(captured.authoring());
    }
    ensure!(!stopped(), optional_read::Unavailable);
    reclaim(&writer, deadline).await?;
    let generation = format!("{:032x}", rand::random::<u128>());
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
    let summary = serde_json::to_string(
        &json!({"sides":summary,"prepared_at":chrono::Utc::now().to_rfc3339()}),
    )?;
    let total = rows.len();
    writer.optional_until(deadline.min(Instant::now() + Duration::from_secs(2)), move |db| {
        let tx = db.transaction()?;
        ensure!(basis(&tx)? == captured, catalog::Stale);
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
        for route in row
            .route
            .iter()
            .chain(row.owners.iter().map(|owner| &owner.lead_in))
        {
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
    ensure!(
        !super::exclusion::covers_edge(db, color, position, target, movement)?,
        "Restore this move to coverage before saving it here."
    );
    Ok(())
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
        .find(|owner| owner.repertoire == repertoire);
    let route = row
        .route
        .or_else(|| owner.as_ref().map(|owner| owner.lead_in.clone()))
        .ok_or(catalog::Stale)?;
    let board = chess::board_at(&route, route.moves.len())?;
    ensure!(
        chess::color_name(board.turn()) == row.color
            && chess::within_learner_horizon(&board, board.turn(), HORIZON)
            && chess::position_id(&board) == row.position,
        catalog::Stale
    );
    if row.combined {
        row.authority.ok_or(catalog::Stale)?.recheck(db)?;
        let base = crate::opening_variants::coverage_base(db, repertoire, &row.color)?;
        let variant = base.as_ref().map(|_| repertoire.to_owned());
        let base = base.unwrap_or_else(|| repertoire.to_owned());
        catalog::existing_repertoire(db, &base, &row.color)?;
        chess::visit_route(&route, |_, board, movement| {
            check_reply(
                db,
                &row.color,
                &chess::position_id(board),
                repertoire,
                &chess::uci(movement),
            )
        })?;
        let revision = super::revision(db, &base)?;
        if variant.is_none() {
            ensure!(
                catalog::current_opening_reply(db, &base, &row.position)?.is_none(),
                catalog::Stale
            );
        }
        return Ok((
            super::Scan {
                repertoire: base,
                color: row.color,
                variant,
                dataset: None,
                route,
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
        ));
    }
    let owner = owner.ok_or(catalog::Stale)?;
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
            if let Err(error) = prepare(path, writer, dataset, None).await {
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
pub(crate) async fn run_nightly(
    path: PathBuf,
    writer: writer::Writer,
    dataset: String,
    day: String,
) -> Result<()> {
    let Ok(_permit) = PREPARATION.try_acquire() else {
        return Ok(());
    };
    let claim_day = day.clone();
    let deadline = || Instant::now() + Duration::from_secs(2);
    let claimed = writer
        .optional_until(deadline(), move |db| {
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
        .await?;
    if !claimed {
        return Ok(());
    }
    let result = prepare(path, writer.clone(), dataset, Some(day.clone())).await;
    if result.is_err() && !*writer.stopping().borrow() {
        writer
            .optional_until(deadline(), move |db| {
                db.execute(
                    "UPDATE coverage_nightly SET status='unavailable' WHERE singleton=1 AND day=?1",
                    [day],
                )?;
                Ok(())
            })
            .await?;
    }
    result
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
    let Some(proof) = &gap.proof else {
        return Ok(true);
    };
    if protected.contains(&gap.position)
        || protected.iter().any(|position| proof.contains(position))
    {
        return Ok(true);
    }
    if let Some(route) = &gap.route {
        return chess::route_crosses_positions(route, protected, check);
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
        let authorable = match &gap.authority {
            Some(captured) => captured == &AuthoringBasis::capture(&tx)?,
            None => !gap.combined || gap.route.is_none(),
        };
        let position = gap.position.clone();
        let (route, color) = if let Some(route) = gap.route {
            (route, gap.color)
        } else {
            let (scan, _, _) = selected_owner(&tx, gap, &address.repertoire)?;
            (scan.route, scan.color)
        };
        Ok(json!({"status":"ready","route":route,"color":color,"position":position,"authorable":authorable,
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
            let mut gap: RankedGap = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            if row_withheld(&gap, &protected, &check)? {
                gaps.push(json!({"withheld":true}));
                continue;
            }
            let mut displayed = BTreeSet::new();
            gap.owners.retain(|owner| displayed.insert(owner.repertoire.clone()));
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

pub(super) fn compare_rows(a: &RankedGap, b: &RankedGap) -> std::cmp::Ordering {
    compare(
        (b.score, b.encounters, b.maia),
        (a.score, a.encounters, a.maia),
    )
    .then_with(|| a.position.cmp(&b.position))
    .then_with(|| a.color.cmp(&b.color))
}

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
        let mut row = RankedGap::combined(
            position,
            "white".into(),
            Vec::new(),
            Some(0.12),
            None,
            None,
            Some(BTreeSet::new()),
        )
        .with_route(lead_in, Vec::new(), None);
        row.authority = Some(AuthoringBasis::capture(&db)?);
        db.execute("INSERT INTO priority_gap_stage(generation,next_ordinal,published) VALUES('snapshot',1,1)", [])?;
        db.execute(
            "INSERT INTO priority_gap_row VALUES('snapshot',0,?1)",
            [serde_json::to_string(&row)?],
        )?;
        assert!(selected(&db, "snapshot", 0, &second).is_ok());
        let continuation = catalog::OpeningInput {
            name: "Against the Sicilian".into(),
            color: "white".into(),
            start_at: 2,
            route: chess::parse_gap_pgn("1. e4 c5 2. Nf3")?.main,
        };
        catalog::save_opening(&db, &continuation, Some(&first))?;
        assert!(
            matches!(selected(&db, "snapshot", 0, &second), Err(error) if error.is::<catalog::Stale>())
        );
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
        let mut row = RankedGap::combined(
            position,
            "white".into(),
            vec![Owner {
                repertoire: repertoire.clone(),
                reply_revision: super::super::revision(&db, &repertoire)?,
                anchor_plies: 0,
                anchor_line: repertoire.clone(),
                lead_in,
            }],
            None,
            Some(1),
            Some(1),
            Some(BTreeSet::new()),
        );
        row.combined = false;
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
        let route_a = chess::parse_gap_pgn("1. Nf3 d5 2. d4 Nf6")?.main;
        let route_b = chess::parse_gap_pgn("1. d4 Nf6 2. Nf3 d5")?.main;
        let route_c = chess::parse_gap_pgn("1. d4 d5 2. Nf3 Nf6")?.main;
        let position = position_after("1. Nf3 d5 2. d4 Nf6")?;
        let other = chess::parse_gap_pgn("1. e4 c5")?.main;
        let mut rows = [
            RankedGap::combined(
                position,
                "white".into(),
                vec![
                    Owner::combined(&first, route_a.clone()),
                    Owner::combined(&second, route_b.clone()),
                ],
                Some(0.9),
                Some(3),
                Some(4),
                Some(BTreeSet::from([
                    chess::position_id(&chess::board_at(&route_a, 2)?),
                    chess::position_id(&chess::board_at(&route_c, 2)?),
                ])),
            )
            .with_route(route_b, vec![0, 1], None),
            RankedGap::combined(
                position_after("1. e4 c5")?,
                "white".into(),
                vec![Owner::combined(&unrelated, other.clone())],
                Some(0.2),
                Some(1),
                Some(4),
                Some(BTreeSet::new()),
            )
            .with_route(other, vec![2], None),
        ];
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
            repertoire: second.clone(),
        };
        let open = body(list(path.clone(), page(0), unprotected).await).await?;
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
        let mut row = RankedGap::combined(
            position,
            "white".into(),
            vec![Owner {
                repertoire: original.clone(),
                reply_revision: super::super::revision(&db, &original)?,
                anchor_plies: 0,
                anchor_line: original.clone(),
                lead_in: route,
            }],
            Some(0.12),
            None,
            None,
            Some(BTreeSet::new()),
        );
        row.combined = false;
        db.execute(
            "INSERT INTO priority_gap_row VALUES('snapshot',0,?1)",
            [serde_json::to_string(&row)?],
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
