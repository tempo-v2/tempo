//! Openings owns the review address, engine interpretation and confirmed edit.
use crate::db::interactive::opening_authoring;
use crate::http_result::{ApiError, ApiResult, ViewResult};
use crate::{
    json_view::json_view, catalog, chess, db, gap_pgn,
    opening_engine, opening_replacement, optional_read, repertoire_similarity as similarity,
    tactic_worker_protocol as wire, writer,
};
use anyhow::{Context as _, Result, ensure};
use axum::{Json, response::IntoResponse};
use pgn_reader::shakmaty::{Chess, Position, san::SanPlus};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

pub(crate) const READ_TIME: Duration = Duration::from_secs(2);
const READ_STEPS: u32 = 8_000_000;
const ANALYSIS_TIME: Duration = Duration::from_secs(9);
const IMPROVEMENT_CP: i64 = 50;
const NEAR_BEST_CP: i64 = 30;

#[derive(Debug)]
pub enum Rejected {
    Invalid,
    Stale,
    Withheld,
}
impl std::fmt::Display for Rejected {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str(match self {
            Self::Invalid => "This repertoire review request is invalid.",
            Self::Stale => "The repertoire changed. Scan it again before continuing.",
            Self::Withheld => "This saved reply is hidden during your active Study exercise.",
        })
    }
}
impl std::error::Error for Rejected {}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    dataset: String,
    repertoire: String,
    color: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Basis {
    selection: Selection,
    replies: i64,
    lines: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Address {
    basis: Basis,
    positions: [String; 2],
}

impl Selection {
    fn validate(&self, connection: &Connection) -> Result<()> {
        ensure!(
            !self.dataset.is_empty()
                && self.dataset.len() <= 256
                && !self.repertoire.is_empty()
                && self.repertoire.len() <= 256
                && matches!(self.color.as_str(), "white" | "black"),
            Rejected::Invalid
        );
        ensure!(db::dataset(connection)? == self.dataset, Rejected::Stale);
        Ok(())
    }
}

impl Basis {
    fn read(db: &Connection, selection: Selection) -> Result<Self> {
        selection.validate(db)?;
        Ok(Self {
            replies: catalog::authored_reply_revision(db, &selection.repertoire)?,
            lines: opening_replacement::revision(db, &selection.repertoire)?,
            selection,
        })
    }

    fn check(&self, db: &Connection) -> Result<()> {
        let current = Self::read(db, self.selection.clone())?;
        ensure!(
            current.replies == self.replies && current.lines == self.lines,
            Rejected::Stale
        );
        Ok(())
    }
}

fn valid_address(address: &Address) -> Result<()> {
    ensure!(
        address.positions[0] < address.positions[1]
            && address
                .positions
                .iter()
                .all(|position| position.len() == 64
                    && position.bytes().all(|b| b.is_ascii_hexdigit())),
        Rejected::Invalid
    );
    Ok(())
}

#[derive(Serialize)]
struct Pair {
    address: Address,
    distance: u32,
    replies: [Reply; 2],
}

#[derive(Serialize)]
struct Reply {
    fen: String,
    san: String,
    cross_san: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanRequest {
    selection: Selection,
    after: Option<ScanPage>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScanPage {
    basis: Basis,
    cursor: similarity::PairCursor,
}

#[derive(Serialize)]
struct Scan {
    disclosure_basis: String,
    positions: usize,
    matches: usize,
    pairs: Vec<Pair>,
    next: Option<ScanPage>,
}

/// Reauthorize every visible row without repeating the authored pair search.
pub async fn disclosure(database: PathBuf) -> ViewResult {
    let bytes = optional_read::read_until(
        optional_read::Reader::RepertoireReviewDisclosure,
        database,
        |db, _| {
            let tx = db.transaction()?;
            let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
            Ok(json!({
                "dataset": db::dataset(&tx)?,
                "disclosure_basis": crate::opening_disclosure::basis(&withheld),
                // Older parked drafts lack the issued address needed to
                // check for overlap. Authorize them only without a blind line.
                "legacy_drafts_allowed": withheld.is_empty(),
            }))
        },
    )
    .await
    .map_err(ApiError)?;
    Ok(json_view(bytes))
}

pub async fn scan(database: PathBuf, admission: optional_read::Admission, request: ScanRequest) -> ViewResult {
    let bytes = admission.project(
        database,
        READ_STEPS,
        move |db, stopped| scan_repertoire(db, request, stopped),
        optional_read::encode,
    )
    .await
    .map_err(ApiError)?;
    Ok(json_view(bytes))
}

fn scan_repertoire(
    db: &mut Connection,
    request: ScanRequest,
    stopped: &dyn Fn() -> bool,
) -> Result<Scan> {
    let withheld = crate::study_disclosure::withheld_opening_positions(db)?;
    let report = scan_authored(db, request, &withheld, stopped)?;
    ensure!(
        crate::opening_disclosure::basis(&withheld)
            == crate::opening_disclosure::basis(
                &crate::study_disclosure::withheld_opening_positions(db)?
            ),
        Rejected::Withheld
    );
    Ok(report)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OffersRequest {
    selection: Selection,
    addresses: Vec<Address>,
}

#[derive(Serialize)]
struct Offers {
    available: Vec<usize>,
    cross_pairs: Vec<CrossPractice>,
}

pub async fn offers(database: PathBuf, admission: optional_read::Admission, request: OffersRequest) -> ViewResult {
    let bytes = admission.project(
        database,
        READ_STEPS,
        move |db, stopped| practice_offers(db, request, stopped),
        optional_read::encode,
    )
    .await
    .map_err(ApiError)?;
    Ok(json_view(bytes))
}

// The authoring report has no dependency on this separately admitted read.
// Every address is checked against the selected book and the same snapshot.
fn practice_offers(
    db: &mut Connection,
    request: OffersRequest,
    stopped: &dyn Fn() -> bool,
) -> Result<Offers> {
    ensure!(request.addresses.len() <= 24, Rejected::Invalid);
    let tx = db.transaction()?;
    request.selection.validate(&tx)?;
    let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
    let mut available = Vec::new();
    for (index, address) in request.addresses.iter().enumerate() {
        ensure!(!stopped(), optional_read::Unavailable);
        ensure!(address.basis.selection == request.selection, Rejected::Invalid);
        load_disclosed_pair(&tx, address, &withheld)?;
        if published_pair(&tx, address)?.is_some() {
            available.push(index);
        }
    }
    let cross_pairs = cross_practice(&tx, &request.selection, &withheld, stopped)?;
    tx.commit()?;
    ensure!(
        crate::opening_disclosure::basis(&withheld)
            == crate::opening_disclosure::basis(
                &crate::study_disclosure::withheld_opening_positions(db)?
            ),
        Rejected::Withheld
    );
    Ok(Offers { available, cross_pairs })
}

fn scan_authored(
    db: &mut Connection,
    request: ScanRequest,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Scan> {
    let tx = db.transaction()?;
    let basis = Basis::read(&tx, request.selection)?;
    let cursor = request
        .after
        .map(|after| {
            ensure!(
                after.basis.selection == basis.selection
                    && after.basis.replies == basis.replies
                    && after.basis.lines == basis.lines,
                Rejected::Stale
            );
            Ok(after.cursor)
        })
        .transpose()?;
    if let Some(cursor) = &cursor {
        check_positions(&cursor.positions, withheld)?;
    }
    let input =
        similarity::scan_snapshot(&tx, &basis.selection.repertoire, &basis.selection.color)?;
    tx.commit()?;
    let result = similarity::close_pairs(input, cursor, withheld, stopped)?;
    let mut pairs = Vec::with_capacity(result.pairs.len());
    for pair in result.pairs {
        ensure!(!stopped(), optional_read::Unavailable);
        let replies = pair.replies.each_ref();
        let address = Address {
            basis: basis.clone(),
            positions: replies.map(|reply| reply.position.clone()),
        };
        pairs.push(Pair {
            address,
            distance: pair.distance,
            replies: [
                describe(replies[0], replies[1])?,
                describe(replies[1], replies[0])?,
            ],
        });
    }
    Ok(Scan {
        disclosure_basis: crate::opening_disclosure::basis(withheld),
        positions: result.positions,
        matches: result.matches,
        pairs,
        next: result.next.map(|cursor| ScanPage { basis, cursor }),
    })
}

fn describe(reply: &similarity::SimilarReply, other: &similarity::SimilarReply) -> Result<Reply> {
    let board = chess::position(&reply.fen)?;
    let own = chess::parse_move(&board, &reply.movement)?;
    let cross = chess::parse_move(&board, &other.movement).ok();
    Ok(Reply {
        fen: reply.fen.clone(),
        san: SanPlus::from_move(board.clone(), own).to_string(),
        cross_san: cross.map(|movement| SanPlus::from_move(board, movement).to_string()),
    })
}

fn check_positions(positions: &[String], withheld: &[String]) -> Result<()> {
    ensure!(!positions.iter().any(|position| withheld.contains(position)), Rejected::Withheld);
    Ok(())
}

fn disclosed_route_positions(route: &chess::Route, positions: &mut Vec<String>, stopped: &dyn Fn() -> bool) -> Result<()> {
    chess::visit_route(route, |_, board, _| {
        ensure!(!stopped(), optional_read::Unavailable);
        positions.push(chess::position_id(board));
        Ok(())
    })?;
    Ok(())
}

fn published_pair(
    db: &Connection,
    address: &Address,
) -> Result<Option<crate::contrast_content::Pair>> {
    let [a, b] = &address.positions;
    let id = db.query_row(
        "SELECT id FROM contrast_pair INDEXED BY contrast_positions
         WHERE generation=(SELECT generation FROM contrast_head WHERE singleton=1) AND a=?1 AND b=?2",
        (a, b), |r| r.get::<_, String>(0),
    ).optional()?;
    let Some(id) = id else { return Ok(None) };
    let Some(pair) = crate::contrast_discovery::load(db, &id)? else {
        return Ok(None);
    };
    let selected = &address.basis.selection;
    if pair.color != selected.color
        || pair.boards[0].position != *a
        || pair.boards[1].position != *b
        || crate::contrast_discovery::selected_membership(db, &pair, &selected.repertoire)?
            != [true, true]
    {
        return Ok(None);
    }
    Ok(Some(pair))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CrossAddress {
    contrast_id: String,
    selection: Selection,
}

#[derive(Serialize)]
struct CrossPractice {
    address: CrossAddress,
    other_label: Option<String>,
}

// Membership is published separately from pair identity. Both a primary
// occurrence and any equivalent, introduced occurrences can offer the pair.
fn cross_practice(
    db: &Connection,
    selection: &Selection,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<CrossPractice>> {
    let mut query = db.prepare(
        "SELECT id,other FROM contrast_cross
         WHERE generation=(SELECT generation FROM contrast_head WHERE singleton=1)
           AND repertoire=?1 ORDER BY rank LIMIT 24",
    )?;
    let mut rows = query.query([&selection.repertoire])?;
    let mut offers = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(!stopped(), optional_read::Unavailable);
        let id: String = row.get(0)?;
        let other: String = row.get(1)?;
        let Some(pair) = crate::contrast_discovery::load(db, &id)? else {
            continue;
        };
        if pair.color != selection.color
            || !crate::contrast_discovery::cross_available(db, &pair, &selection.repertoire, &other)?
        {
            continue;
        }
        if pair
            .boards
            .iter()
            .any(|board| withheld.contains(&board.position))
        {
            continue;
        }
        offers.push(CrossPractice {
            address: CrossAddress {
                contrast_id: id,
                selection: selection.clone(),
            },
            other_label: catalog::repertoire_label(db, &other, &selection.color)
                .ok()
                .flatten(),
        });
    }
    Ok(offers)
}

pub(crate) fn practice(db: &Connection, input: &Value) -> Result<crate::contrast_content::Pair> {
    if input.get("contrast_id").is_some() {
        let address: CrossAddress =
            serde_json::from_value(input.clone()).map_err(|_| Rejected::Invalid)?;
        address.selection.validate(db)?;
        let pair =
            crate::contrast_discovery::load(db, &address.contrast_id)?.ok_or(Rejected::Stale)?;
        let other = db.query_row(
            "SELECT other FROM contrast_cross
             WHERE generation=(SELECT generation FROM contrast_head WHERE singleton=1)
               AND repertoire=?1 AND id=?2",
            (&address.selection.repertoire, &address.contrast_id),
            |row| row.get::<_, String>(0),
        ).optional()?.ok_or(Rejected::Stale)?;
        ensure!(
            pair.color == address.selection.color
                && crate::contrast_discovery::cross_available(
                    db, &pair, &address.selection.repertoire, &other,
                )?,
            Rejected::Stale
        );
        let withheld = crate::study_disclosure::withheld_opening_positions(db)?;
        ensure!(
            !pair
                .boards
                .iter()
                .any(|board| withheld.contains(&board.position)),
            Rejected::Withheld
        );
        return Ok(pair);
    }
    let address: Address = serde_json::from_value(input.clone()).map_err(|_| Rejected::Invalid)?;
    load_pair(db, &address)?;
    published_pair(db, &address)?.ok_or_else(|| Rejected::Stale.into())
}

fn load_pair(db: &Connection, address: &Address) -> Result<[catalog::AuthoredReplyPosition; 2]> {
    load_disclosed_pair(db, address, &crate::study_disclosure::withheld_opening_positions(db)?)
}

fn load_disclosed_pair(
    db: &Connection,
    address: &Address,
    withheld: &[String],
) -> Result<[catalog::AuthoredReplyPosition; 2]> {
    valid_address(address)?;
    address.basis.check(db)?;
    check_positions(&address.positions, withheld)?;
    let selection = &address.basis.selection;
    let load = |position: &str| {
        catalog::authored_reply_position(db, &selection.repertoire, &selection.color, position)?
            .ok_or_else(|| anyhow::Error::from(Rejected::Stale))
    };
    let replies = [load(&address.positions[0])?, load(&address.positions[1])?];
    ensure!(
        replies[0].movement != replies[1].movement
            && similarity::close_enough(&replies[0].fen, &replies[1].fen)?,
        Rejected::Invalid
    );
    Ok(replies)
}

#[derive(Serialize)]
struct Routes {
    lines: [Option<String>; 2],
    limited: bool,
    targets: [catalog::OpeningReplyTarget; 2],
}

pub async fn routes(database: PathBuf, admission: optional_read::Admission, address: Address) -> ViewResult {
    let bytes = admission.project(
        database,
        READ_STEPS,
        move |db, stopped| {
            let tx = db.transaction()?;
            let replies = load_pair(&tx, &address)?;
            let selection = &address.basis.selection;
            let check = || {
                ensure!(!stopped(), optional_read::Unavailable);
                Ok(())
            };
            let wanted = address
                .positions
                .iter()
                .zip(&replies)
                .map(|(position, reply)| (position.clone(), reply.version.clone()))
                .collect();
            let contexts = catalog::reply_contexts_until(
                &tx,
                &selection.repertoire,
                &selection.color,
                wanted,
                &check,
            )?;
            let withheld = crate::study_disclosure::withheld_opening_positions(&tx)?;
            for route in contexts.routes.values() {
                let mut positions = Vec::new();
                disclosed_route_positions(route, &mut positions, stopped)?;
                check_positions(&positions, &withheld)?;
            }
            let line = |i: usize| {
                contexts
                    .routes
                    .get(&address.positions[i])
                    .map(|route| {
                        gap_pgn::line_text(route, &address.positions[i], &replies[i].movement)
                    })
                    .transpose()
            };
            let target = |i: usize| catalog::opening_comparison_target(
                &tx, (&selection.repertoire, &selection.color), &address.positions[i], Some(&replies[i].version),
            )?.ok_or_else(|| anyhow::Error::from(Rejected::Stale));
            Ok(Routes {
                lines: [line(0)?, line(1)?],
                limited: contexts.limited,
                targets: [target(0)?, target(1)?],
            })
        },
        optional_read::encode,
    )
    .await
    .map_err(ApiError)?;
    Ok(json_view(bytes))
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Evidence {
    Compared {
        depth: u8,
        boards: [BoardEvidence; 2],
        assessment: Assessment,
    },
    DifferentLegalMoves,
    Busy,
    Unavailable,
}

#[derive(Serialize)]
struct BoardEvidence {
    saved: Line,
    alternative: Line,
    best: wire::Score,
    best_san: String,
    gain_cp: Option<i64>,
}

#[derive(Serialize)]
struct Line {
    score: wire::Score,
    variation: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Assessment {
    Prefer { keep: usize },
    EachFavorsOwn,
    Mixed,
}

fn comparison(
    board: &Chess,
    moves: &[String; 2],
    analysis: wire::ReplyComparison,
    positions: &mut Vec<String>,
) -> Result<Option<(String, BoardEvidence)>> {
    let wire::ReplyComparison::Evaluated {
        engine,
        depth,
        best,
        lines,
    } = analysis
    else {
        return Ok(None);
    };
    ensure!(
        depth == wire::REPLY_COMPARISON_DEPTH && lines.len() == 2,
        Rejected::Invalid
    );
    let side = if board.turn().is_white() {
        wire::Side::White
    } else {
        wire::Side::Black
    };
    ensure!(valid_score(best.score), Rejected::Invalid);
    let best_move = chess::parse_move(board, &best.first_move)?;
    let best_san = SanPlus::from_move(board.clone(), best_move).to_string();
    let mut line = |movement: &String| {
        let root = lines
            .iter()
            .find(|root| &root.first_move == movement)
            .context("Missing root")?;
        ensure!(
            root.variation.first() == Some(movement)
                && root.variation.len() <= wire::REPLY_COMPARISON_PLIES
                && valid_score(root.score)
                && root.score.order(side) <= best.score.order(side)
                && (root.first_move != best.first_move
                    || root.score.order(side) == best.score.order(side)),
            Rejected::Invalid
        );
        let (last, prefix) = root.variation.split_last().context("Missing engine line")?;
        let route = chess::Route {
            fen: chess::fen(board),
            moves: prefix.to_vec(),
        };
        let position = chess::position_id(&chess::board_at(&route, prefix.len())?);
        let variation = gap_pgn::line_text(&route, &position, last)?;
        disclosed_route_positions(&chess::Route { fen: route.fen, moves: root.variation.clone() }, positions, &|| false)?;
        Ok(Line {
            score: root.score,
            variation,
        })
    };
    let saved = line(&moves[0])?;
    let alternative = line(&moves[1])?;
    let gain_cp = cp_gain(saved.score, alternative.score, side);
    Ok(Some((
        engine,
        BoardEvidence {
            saved,
            alternative,
            best: best.score,
            best_san,
            gain_cp,
        },
    )))
}

fn valid_score(score: wire::Score) -> bool {
    !matches!(score, wire::Score::Mate { moves: 0, .. })
}

fn cp_gain(from: wire::Score, to: wire::Score, side: wire::Side) -> Option<i64> {
    let (from_kind, from_score) = from.order(side);
    let (to_kind, to_score) = to.order(side);
    (from_kind == 0 && to_kind == 0).then_some(to_score - from_score)
}

fn improves(from: wire::Score, to: wire::Score, side: wire::Side) -> bool {
    cp_gain(from, to, side).map_or_else(
        || to.order(side).0 > from.order(side).0,
        |gain| gain >= IMPROVEMENT_CP,
    )
}

fn near_best(score: wire::Score, best: wire::Score, side: wire::Side) -> bool {
    cp_gain(score, best, side).map_or_else(
        || score.order(side).0 == 1 && best.order(side).0 == 1,
        |loss| loss <= NEAR_BEST_CP,
    )
}

fn assess(boards: &[BoardEvidence; 2], side: wire::Side) -> Assessment {
    for [keep, change] in [[0, 1], [1, 0]] {
        let a = &boards[keep];
        let b = &boards[change];
        if improves(b.saved.score, b.alternative.score, side)
            && near_best(a.saved.score, a.best, side)
            && near_best(b.alternative.score, b.best, side)
        {
            return Assessment::Prefer { keep };
        }
    }
    if boards
        .iter()
        .all(|board| board.saved.score.order(side) > board.alternative.score.order(side))
    {
        return Assessment::EachFavorsOwn;
    }
    Assessment::Mixed
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompareTargets {
    dataset: String,
    targets: [catalog::OpeningReplyTarget; 2],
}

impl CompareTargets {
    pub(crate) fn resolve(
        &self,
        db: &Connection,
        withheld: &[String],
    ) -> Result<[catalog::AuthoredReplyPosition; 2]> {
        ensure!((1..=64).contains(&self.dataset.len()) && self.targets.iter().all(|target|
            target.card.len() == 64 && target.card.bytes().all(|byte| byte.is_ascii_hexdigit())
                && (1..=128).contains(&target.version.len())), Rejected::Invalid);
        ensure!(db::dataset(db)? == self.dataset, Rejected::Stale);
        let load = |target| catalog::opening_comparison_reply(db, target)?
            .ok_or_else(|| anyhow::Error::from(Rejected::Stale));
        let replies = [load(&self.targets[0])?, load(&self.targets[1])?];
        let boards = [chess::strict_position(&replies[0].fen)?, chess::strict_position(&replies[1].fen)?];
        let ids = boards.each_ref().map(chess::position_id);
        ensure!(boards[0].turn() == boards[1].turn() && ids[0] != ids[1]
            && replies[0].movement != replies[1].movement, Rejected::Invalid);
        ensure!(ids.iter().all(|position| !withheld.contains(position)), Rejected::Withheld);
        Ok(replies)
    }
}

// Both comparison entry points consume one shared turn. Its clock includes
// the request body, both disclosure reads, and both engine searches.
pub(crate) struct ComparisonTurn {
    slot: std::sync::Arc<tokio::sync::SemaphorePermit<'static>>,
    pub(crate) deadline: tokio::time::Instant,
}

impl ComparisonTurn {
    pub(crate) fn reserve() -> Result<Self, axum::response::Response> {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let deadline = tokio::time::Instant::now() + ANALYSIS_TIME;
        let permit = SLOT.try_acquire().map_err(|_| Json(Evidence::Busy).into_response())?;
        Ok(Self { slot: std::sync::Arc::new(permit), deadline })
    }
}

pub async fn analyze(
    database: PathBuf,
    engine: Option<opening_engine::Endpoint>,
    turn: ComparisonTurn,
    address: Address,
) -> ViewResult {
    compare_addressed(database, engine, turn, move |db| load_pair(db, &address)).await
}

pub(crate) async fn compare_published(
    database: PathBuf,
    engine: Option<opening_engine::Endpoint>,
    turn: ComparisonTurn,
    input: CompareTargets,
) -> ViewResult {
    compare_addressed(database, engine, turn, move |db| {
        input.resolve(db, &crate::study_disclosure::withheld_opening_positions(db)?)
    }).await
}

async fn compare_addressed(
    database: PathBuf,
    engine: Option<opening_engine::Endpoint>,
    turn: ComparisonTurn,
    load: impl Fn(&Connection) -> Result<[catalog::AuthoredReplyPosition; 2]> + Send + Sync + 'static,
) -> ViewResult {
    let load = std::sync::Arc::new(load);
    let initial = load.clone();
    let replies = read_for_analysis(database.clone(), &turn, move |db, _| {
        let tx = db.transaction()?;
        initial(&tx)
    }).await.map_err(ApiError)?;
    let mut disclosed_positions = Vec::new();
    let evidence = compare_pair(engine.as_ref(), replies, turn.deadline, &mut disclosed_positions)
        .await
        .map_err(ApiError)?;
    if !matches!(evidence, Evidence::Compared { .. }) { disclosed_positions.clear(); }
    read_for_analysis(database, &turn, move |db, _| {
        let tx = db.transaction()?;
        load(&tx)?;
        check_positions(&disclosed_positions, &crate::study_disclosure::withheld_opening_positions(&tx)?)
    }).await.map_err(ApiError)?;
    let response = Json(evidence).into_response();
    if tokio::time::Instant::now() >= turn.deadline {
        return Err(ApiError(optional_read::Unavailable.into()));
    }
    Ok(response)
}

async fn read_for_analysis<T: Send + 'static>(
    database: PathBuf,
    turn: &ComparisonTurn,
    work: impl FnOnce(&mut Connection, &dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> Result<T> {
    // A cancelled HTTP delivery must not free this turn during physical SQLite work.
    let slot = turn.slot.clone();
    optional_read::project_before(
        optional_read::Reader::RepertoireReviewPair,
        database,
        turn.deadline
            .into_std()
            .min(Instant::now() + optional_read::DEADLINE),
        optional_read::VM_BUDGET,
        work,
        move |value, _, _| { drop(slot); Ok(value) },
    )
    .await
}

async fn compare_pair(
    engine: Option<&opening_engine::Endpoint>,
    replies: [catalog::AuthoredReplyPosition; 2],
    deadline: tokio::time::Instant,
    disclosed_positions: &mut Vec<String>,
) -> Result<Evidence> {
    let boards = [
        chess::position(&replies[0].fen)?,
        chess::position(&replies[1].fen)?,
    ];
    if boards.iter().any(|board| {
        replies
            .iter()
            .any(|reply| chess::parse_move(board, &reply.movement).is_err())
    }) {
        return Ok(Evidence::DifferentLegalMoves);
    }
    let mut comparisons = Vec::with_capacity(2);
    for i in 0..2 {
        let moves = [replies[i].movement.clone(), replies[1 - i].movement.clone()];
        let reply = opening_engine::compare_replies(
            engine,
            replies[i].fen.clone(),
            moves.clone(),
            deadline,
        )
        .await;
        if matches!(reply, wire::ReplyComparison::Busy) {
            return Ok(Evidence::Busy);
        }
        match comparison(&boards[i], &moves, reply, disclosed_positions) {
            Ok(Some(board)) => comparisons.push(board),
            _ => return Ok(Evidence::Unavailable),
        }
    }
    let [(engine_a, first), (engine_b, second)]: [_; 2] = comparisons
        .try_into()
        .ok()
        .context("Missing position comparison")?;
    if engine_a != engine_b {
        return Ok(Evidence::Unavailable);
    }
    let boards_evidence = [first, second];
    let side = if boards[0].turn().is_white() {
        wire::Side::White
    } else {
        wire::Side::Black
    };
    let assessment = assess(&boards_evidence, side);
    Ok(Evidence::Compared {
        depth: wire::REPLY_COMPARISON_DEPTH,
        boards: boards_evidence,
        assessment,
    })
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    address: Address,
    keep: usize,
}

impl Edit {
    fn identity(&self) -> Result<String> {
        valid_address(&self.address)?;
        ensure!(self.keep < 2, Rejected::Invalid);
        Ok(chess::id(&[
            "repertoire-review-edit-v1",
            &serde_json::to_string(self)?,
        ]))
    }

    fn prepare(
        &self,
        tx: &Connection,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(opening_replacement::Replacement, Vec<String>)> {
        let replies = load_pair(tx, &self.address)?;
        let source = &replies[self.keep];
        let change = 1 - self.keep;
        let board = chess::position(&replies[change].fen)?;
        ensure!(
            chess::parse_move(&board, &source.movement).is_ok(),
            Rejected::Invalid
        );
        let selection = &self.address.basis.selection;
        let check = || {
            ensure!(!stopped(), optional_read::Unavailable);
            Ok(())
        };
        let replacement = opening_replacement::plan_reply(
            tx,
            &selection.repertoire,
            &selection.color,
            self.address.positions[change].clone(),
            source.movement.clone(),
            opening_replacement::RetainReply {
                position: &self.address.positions[self.keep],
                version: &source.version,
            },
            &check,
        )?;
        let mut positions = self.address.positions.to_vec();
        for line in &replacement.impact {
            disclosed_route_positions(&line.before_route, &mut positions, stopped)?;
            if let Some(route) = &line.after_route {
                disclosed_route_positions(route, &mut positions, stopped)?;
            }
        }
        check_positions(&positions, &crate::study_disclosure::withheld_opening_positions(tx)?)?;
        Ok((replacement, positions))
    }
}

pub async fn preview(database: PathBuf, admission: optional_read::Admission, edit: Edit) -> ViewResult {
    let command = edit.identity().map_err(ApiError)?;
    let bytes = admission.project(
        database,
        READ_STEPS,
        move |db, stopped| {
            let tx = db.transaction()?;
            let (replacement, _) = edit.prepare(&tx, stopped)?;
            let over_budget = !opening_authoring::replacement_fits(&tx, &replacement, catalog::ONLINE_WRITE_LIMIT)?;
            Ok(json!({ "command": command, "edit": edit, "impact": replacement.impact, "over_budget": over_budget }))
        }, optional_read::encode
    ).await.map_err(ApiError)?;
    Ok(json_view(bytes))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Confirm {
    command: String,
    edit: Edit,
}

pub async fn save(database: PathBuf, writer: writer::Writer, input: Confirm) -> ApiResult {
    ensure_match(&input).map_err(ApiError)?;
    let on_disk = input.command.clone();
    let edit = input.edit;
    let deadline = Instant::now() + READ_TIME;
    let prepared = optional_read::project_before(
        optional_read::Reader::RepertoireReviewSave,
        database,
        deadline,
        READ_STEPS,
        {
            let edit = edit.clone();
            move |db, stopped| {
                let tx = db.transaction()?;
                edit.address.basis.selection.validate(&tx)?;
                if let Some(receipt) = opening_replacement::receipt(&tx, &on_disk)? {
                    return Ok(Err(receipt));
                }
                let (replacement, disclosed_positions) = edit.prepare(&tx, stopped)?;
                ensure!(
                    opening_authoring::replacement_fits(
                        &tx,
                        &replacement,
                        catalog::ONLINE_WRITE_LIMIT
                    )?,
                    opening_replacement::OverBudget
                );
                Ok(Ok((replacement, disclosed_positions)))
            }
        },
        |prepared, _, _| Ok(prepared),
    )
    .await
    .map_err(ApiError)?;
    match prepared {
        Ok((replacement, disclosed_positions)) => writer
            .foreground(move |db| commit(db, &edit, &input.command, replacement, &disclosed_positions))
            .await
            .map(Json)
            .map_err(ApiError),
        Err(receipt) => Ok(Json(receipt)),
    }
}

fn ensure_match(input: &Confirm) -> Result<()> {
    ensure!(input.command == input.edit.identity()?, Rejected::Invalid);
    Ok(())
}

fn commit(
    db: &mut Connection,
    edit: &Edit,
    command: &str,
    replacement: opening_replacement::Replacement,
    disclosed_positions: &[String],
) -> Result<Value> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    edit.address.basis.selection.validate(&tx)?;
    if let Some(receipt) = opening_replacement::receipt(&tx, command)? {
        return Ok(receipt);
    }
    edit.address.basis.check(&tx)?;
    check_positions(disclosed_positions, &crate::study_disclosure::withheld_opening_positions(&tx)?)?;
    let before = tx.total_changes();
    let lines = opening_authoring::apply_replacement(
        &tx,
        &edit.address.basis.selection.repertoire,
        &replacement,
    )?;
    let reply = json!({ "command": command, "lines": lines });
    opening_replacement::record_receipt(&tx, command, &reply)?;
    ensure!(
        tx.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64,
        opening_replacement::OverBudget
    );
    tx.commit()?;
    Ok(reply)
}

#[cfg(test)]
mod tests;
