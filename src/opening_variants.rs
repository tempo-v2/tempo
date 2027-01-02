//! Openings owns variant deltas. Coverage receives the resolved authored replies.
use crate::http_result::ApiError;
use crate::{catalog, chess};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::{Chess, Position};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
};


#[derive(Deserialize)]
pub struct ListQuery {
    dataset: String,
}

impl ListQuery {
    pub(crate) fn check_dataset(&self, db: &Connection) -> Result<String> {
        let dataset = crate::db::dataset(db)?;
        ensure!(dataset == self.dataset, DatasetChanged);
        Ok(dataset)
    }
}

#[derive(Serialize)]
pub struct Variant {
    pub id: String,
    pub name: String,
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Basis {
    pub replies: i64,
    pub lines: i64,
    pub variant: i64,
}

fn revision(db: &Connection, base: &str, color: &str, id: &str) -> Result<i64> {
    db.query_row(
        "SELECT revision FROM opening_variant WHERE id=?1 AND base=?2 AND color=?3",
        (id, base, color),
        |row| row.get(0),
    )
    .optional()?
    .context("This variant is unavailable for the selected repertoire.")
}

pub fn basis(db: &Connection, base: &str, color: &str, id: &str) -> Result<Basis> {
    let variant = revision(db, base, color, id)?;
    Ok(Basis {
        replies: catalog::authored_reply_revision(db, base)?,
        lines: catalog::game_review_revision(db, base, color)?,
        variant,
    })
}

pub(crate) fn coverage_revision(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT revision FROM coverage_variant_revision WHERE singleton=1", [], |row| row.get(0))?)
}

pub(crate) fn coverage_base(db: &Connection, variant: &str, color: &str) -> Result<Option<String>> {
    Ok(db.query_row("SELECT base FROM opening_variant WHERE id=?1 AND color=?2",
        (variant, color), |row| row.get(0)).optional()?)
}

pub(crate) fn coverage_label(
    db: &Connection,
    id: &str,
    color: &str,
) -> Result<Option<(String, String)>> {
    Ok(db
        .query_row(
            "SELECT base,name FROM opening_variant WHERE id=?1 AND color=?2
             AND octet_length(base)<=128 AND octet_length(name)<=?3",
            (id, color, catalog::MAX_NAME_BYTES),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

pub fn name(db: &Connection, variant: &str) -> Result<String> {
    Ok(db.query_row(
        "SELECT name FROM opening_variant WHERE id=?1",
        [variant],
        |row| row.get(0),
    )?)
}

pub fn list(db: &Connection, base: &str, color: &str) -> Result<Vec<Variant>> {
    let mut query = db.prepare(
        "SELECT id,name,revision FROM opening_variant WHERE base=?1 AND color=?2 ORDER BY name LIMIT 128",
    )?;
    Ok(query
        .query_map((base, color), |row| {
            Ok(Variant {
                id: row.get(0)?,
                name: row.get(1)?,
                revision: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn coverage_labels(
    db: &Connection,
    base: &str,
    color: &str,
    limit: usize,
    address_bytes: usize,
) -> Result<Vec<(String, String)>> {
    let mut query = db.prepare_cached(
        "SELECT id,CASE WHEN octet_length(name)<=?5 THEN name END FROM opening_variant
         WHERE base=?1 AND color=?2 AND octet_length(id)<=?4 ORDER BY id LIMIT ?3",
    )?;
    Ok(query
        .query_map(
            (base, color, limit, address_bytes, catalog::MAX_NAME_BYTES),
            |row| {
                let id: String = row.get(0)?;
                let name = row.get_ref(1)?.as_str().unwrap_or(&id).to_owned();
                Ok((id, name))
            },
        )?
        .collect::<rusqlite::Result<_>>()?)
}

/// A variant omitted by the picker may still own or inherit a saved reply.
pub(crate) fn has_unlisted_coverage_variant(
    db: &Connection,
    base: &str,
    color: &str,
    admitted: usize,
) -> Result<bool> {
    Ok(db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM opening_variant WHERE base=?1 AND color=?2 LIMIT 1 OFFSET ?3)",
    )?.query_row((base, color, admitted), |row| row.get(0))?)
}

#[derive(Clone)]
pub struct Reply {
    pub fen: String,
    pub movement: String,
}

type WitnessRoutes = BTreeMap<String, (std::sync::Arc<chess::Route>, usize, String)>;

pub struct Book {
    pub replies: BTreeMap<String, Reply>,
    shared: WitnessRoutes,
    local: WitnessRoutes,
    pub quarantined: BTreeSet<String>,
}

#[derive(Debug)]
pub struct UnownedScope;

impl std::fmt::Display for UnownedScope {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("The line is outside this repertoire and its variant.")
    }
}

impl std::error::Error for UnownedScope {}

pub enum Scope {
    Shared(chess::Route),
    Variant(chess::Route),
    Unowned,
}

pub fn walk(
    route: &chess::Route,
    mut visit: impl FnMut(&Chess, &str, usize) -> Result<bool>,
) -> Result<()> {
    let mut board = chess::position(&route.fen)?;
    for (ply, raw) in route.moves.iter().enumerate() {
        let movement = chess::parse_move(&board, raw)?;
        if !visit(&board, &chess::uci(movement), ply)? {
            return Ok(());
        }
        board.play_unchecked(movement);
    }
    visit(&board, "", route.moves.len())?;
    Ok(())
}

#[derive(Deserialize, Serialize, Clone)]
pub struct Line {
    pub route: chess::Route,
    pub start_at: usize,
    pub replaces: bool,
}

fn lines(db: &Connection, id: &str, stopped: &dyn Fn() -> bool) -> Result<Vec<Line>> {
    let mut query = db.prepare(
        "SELECT route,start_at,replaces FROM opening_variant_line WHERE variant=?1 AND archived=0 AND first_epoch<=(SELECT published_epoch FROM opening_variant WHERE id=?1) AND (last_epoch IS NULL OR last_epoch>(SELECT published_epoch FROM opening_variant WHERE id=?1)) ORDER BY id",
    )?;
    let mut rows = query.query([id])?;
    let mut lines = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(!stopped(), crate::optional_read::Unavailable);
        lines.push(Line {
            route: serde_json::from_str(row.get_ref(0)?.as_str()?)?,
            start_at: row.get(1)?,
            replaces: row.get(2)?,
        });
    }
    Ok(lines)
}

fn record_local_reply(
    replies: &mut BTreeMap<String, Reply>,
    position: String,
    board: &Chess,
    movement: &str,
) -> Result<()> {
    if let Some(previous) = replies.get(&position) {
        ensure!(
            previous.movement == movement,
            "Variant reply conflict at {}: saved {}, proposed {}.", chess::fen(board), previous.movement, movement
        );
    } else {
        replies.insert(
            position,
            Reply {
                fen: chess::fen(board),
                movement: movement.into(),
            },
        );
    }
    Ok(())
}

fn explicit_replies(color: &str, lines: &[Line]) -> Result<BTreeMap<String, Reply>> {
    let mut anchors = BTreeMap::new();
    for line in lines {
        ensure!(
            line.start_at < line.route.moves.len(),
            "Supply an alternate move or continuation of at most 200 plies."
        );
        if line.replaces {
            let board = chess::board_at(&line.route, line.start_at)?;
            ensure!(
                chess::color_name(board.turn()) == color,
                "Choose a move for your repertoire side."
            );
            let movement = chess::parse_move(&board, &line.route.moves[line.start_at])?;
            record_local_reply(
                &mut anchors,
                chess::position_id(&board),
                &board,
                &chess::uci(movement),
            )?;
        }
    }
    Ok(anchors)
}

fn follows_replacement(
    line: &Line,
    anchors: &BTreeMap<String, Reply>,
    shared: &WitnessRoutes,
) -> Result<bool> {
    if line.replaces {
        return Ok(true);
    }
    let mut found = false;
    walk(&line.route, |board, movement, ply| {
        if ply >= line.start_at {
            return Ok(false);
        }
        let position = chess::position_id(board);
        if shared.contains_key(&position) {
            found = false;
        } else if anchors
            .get(&position)
            .is_some_and(|anchor| anchor.movement == movement)
        {
            found = true;
        }
        Ok(true)
    })?;
    Ok(found)
}

/// A local continuation ends at its first return to a retained shared route.
/// Its pasted tail is not an authored variant reply.
fn walk_local(
    color: &str,
    line: &Line,
    shared: &WitnessRoutes,
    mut visit: impl FnMut(String, &Chess, &str, usize) -> Result<()>,
) -> Result<usize> {
    let mut end = line.route.moves.len();
    walk(&line.route, |board, movement, ply| {
        if ply < line.start_at {
            return Ok(true);
        }
        let learner = chess::color_name(board.turn()) == color;
        if ply == line.start_at {
            ensure!(learner, "Choose a move for your repertoire side.");
        }
        let position = chess::position_id(board);
        if shared.contains_key(&position) {
            end = ply;
            return Ok(false);
        }
        visit(position, board, movement, ply)?;
        Ok(true)
    })?;
    Ok(end)
}

pub fn resolve(
    db: &Connection,
    base: &str,
    color: &str,
    variant: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<Book> {
    // Resolution may encounter an unrelated saved replacement. The caller
    // owns disclosure of the requested route, not those private diagnostics.
    (|| -> Result<Book> {
        let local_lines = lines(db, variant, stopped)?;
        let anchors = explicit_replies(color, &local_lines)?;
        resolve_lines(db, base, color, &local_lines, &anchors, stopped, None)
    })().map_err(|_| crate::optional_read::Unavailable.into())
}

/// Resolve only the addressed linked repertoire, under the existing branch
/// capture budget and the caller's disposable-read deadline.
pub(crate) fn resolve_scoped_gap(
    db: &Connection,
    base: &str,
    color: &str,
    variant: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<Book> {
    (|| -> Result<Book> {
        basis(db, base, color, variant)?;
        let local = lines(db, variant, stopped)?;
        let budget = BranchCaptureBudget::new();
        budget.scopes(1)?;
        for line in &local {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            budget.plies(line.route.moves.len())?;
        }
        let anchors = explicit_replies(color, &local)?;
        resolve_lines(db, base, color, &local, &anchors, stopped, Some(&budget))
    })().map_err(|_| crate::optional_read::Unavailable.into())
}

pub(crate) fn has_local_coverage_address(db: &Connection, variant: &str, position: &str) -> Result<bool> {
    const LOOKAHEAD: usize = 129;
    let (examined, present): (usize, bool) = db.query_row(
        "WITH candidates AS MATERIALIZED (
             SELECT line FROM opening_variant_position WHERE (variant,position)=(?1,?2)
             AND first_epoch<=(SELECT published_epoch FROM opening_variant WHERE id=?1)
             AND (last_epoch IS NULL OR last_epoch>(SELECT published_epoch FROM opening_variant WHERE id=?1))
             ORDER BY first_epoch,line LIMIT ?3
         )
         SELECT count(*), coalesce(max(l.archived=0),0)
         FROM candidates p CROSS JOIN opening_variant_line l ON l.variant=?1 AND l.id=p.line",
        (variant, position, LOOKAHEAD), |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    ensure!(present || examined < LOOKAHEAD, crate::optional_read::Unavailable);
    Ok(present)
}

pub(crate) fn local_reply_addresses(line: &Line, color: &str) -> Result<BTreeSet<String>> {
    ensure!(line.start_at < line.route.moves.len(),
        "Invalid saved variant route");
    let mut positions = BTreeSet::new();
    walk(&line.route, |board, movement, ply| {
        if ply >= line.start_at && !movement.is_empty() && chess::color_name(board.turn()) == color {
            positions.insert(chess::position_id(board));
        }
        Ok(true)
    })?;
    Ok(positions)
}

fn index_local_replies(db: &Connection, id: &str, variant: &str, positions: BTreeSet<String>) -> Result<()> {
    let mut insert = db.prepare_cached("INSERT OR IGNORE INTO opening_variant_position(variant,position,line) VALUES(?1,?2,?3)")?;
    for position in positions {
        insert.execute((variant, position, id))?;
    }
    Ok(())
}

/// Stopped migration for retained authored variant lines.
pub(crate) fn backfill_coverage_positions(db: &Connection) -> Result<()> {
    let mut query = db.prepare(
        "SELECT l.variant,l.id,l.route,l.start_at,l.replaces,v.color
         FROM opening_variant_line l CROSS JOIN opening_variant v ON v.id=l.variant",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let line = Line { route: serde_json::from_str(row.get_ref(2)?.as_str()?)?, start_at: row.get(3)?, replaces: row.get(4)? };
        index_local_replies(db, row.get_ref(1)?.as_str()?, row.get_ref(0)?.as_str()?,
            local_reply_addresses(&line, row.get_ref(5)?.as_str()?)?)?;
    }
    Ok(())
}

pub(crate) struct BranchCaptureBudget {
    scopes: Cell<usize>,
    plies: Cell<usize>,
    replies: Cell<usize>,
}

impl BranchCaptureBudget {
    pub(crate) fn new() -> Self {
        Self {
            scopes: Cell::new(128),
            plies: Cell::new(250_000),
            replies: Cell::new(100_000),
        }
    }

    fn charge(left: &Cell<usize>, count: usize, resource: &str) -> Result<()> {
        let remaining = left.get().checked_sub(count).ok_or_else(|| {
            anyhow::anyhow!("Opening branch capture exceeded its {resource} limit")
        })?;
        left.set(remaining);
        Ok(())
    }

    pub(crate) fn scopes(&self, count: usize) -> Result<()> {
        Self::charge(&self.scopes, count, "repertoire and variant scope")
    }

    pub(crate) fn plies(&self, count: usize) -> Result<()> {
        Self::charge(&self.plies, count, "ply")
    }

    pub(crate) fn reply(&self) -> Result<()> {
        Self::charge(&self.replies, 1, "reply read")
    }

    pub(crate) fn scope_lookahead(&self) -> usize {
        self.scopes.get() + 1
    }
}

#[derive(Debug)]
struct UnreachableOverride;

impl std::fmt::Display for UnreachableOverride {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("A variant replacement has no reachable base reply. Review the variant or restore its base line.")
    }
}
impl std::error::Error for UnreachableOverride {}

fn resolve_lines(
    db: &Connection,
    base: &str,
    color: &str,
    lines: &[Line],
    anchors: &BTreeMap<String, Reply>,
    stopped: &dyn Fn() -> bool,
    budget: Option<&BranchCaptureBudget>,
) -> Result<Book> {
    let mut candidates = BTreeMap::new();
    let mut quarantined = BTreeSet::new();
    let mut query = db.prepare(
        "SELECT position_id,fen,answers,quarantined FROM current_opening_cards
         WHERE repertoire_id=?1 AND color=?2 LIMIT 100001",
    )?;
    let mut rows = query.query((base, color))?;
    for count in 0..=100_000 {
        let Some(row) = rows.next()? else {
            break;
        };
        ensure!(
            !stopped() && count < 100_000,
            "Base repertoire exceeds the variant scan budget."
        );
        if let Some(budget) = budget {
            budget.reply()?;
        }
        let id: String = row.get(0)?;
        let answers: Vec<String> = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
        if row.get::<_, bool>(3)? || answers.len() != 1 {
            quarantined.insert(id);
        } else {
            candidates.insert(
                id,
                Reply {
                    fen: row.get(1)?,
                    movement: answers.into_iter().next().unwrap(),
                },
            );
        }
    }
    let mut shared = BTreeMap::new();
    let mut replies = BTreeMap::new();
    let mut seen_replacements = BTreeSet::new();
    let mut retained_conflicts = BTreeSet::new();
    let complete = catalog::visit_authored_routes(db, base, color, stopped, |route| {
        if let Some(budget) = budget {
            budget.plies(route.moves.len())?;
        }
        let route = std::sync::Arc::new(route);
        walk(&route, |board, movement, ply| {
            let position = chess::position_id(board);
            if anchors.contains_key(&position) {
                if candidates.contains_key(&position) {
                    seen_replacements.insert(position);
                }
                return Ok(false);
            }
            shared
                .entry(position.clone())
                .or_insert_with(|| (route.clone(), ply, chess::fen(board)));
            if let Some(reply) = candidates
                .get(&position)
                .filter(|reply| reply.movement == movement)
            {
                replies.insert(position.clone(), reply.clone());
            } else if quarantined.contains(&position) && !candidates.contains_key(&position) {
                retained_conflicts.insert(position);
            }
            Ok(true)
        })
    })?;
    ensure!(
        complete,
        "Base repertoire exceeds the variant route budget."
    );
    if anchors.keys().any(|position| !seen_replacements.contains(position)) {
        return Err(UnreachableOverride.into());
    }
    let mut local = BTreeMap::new();
    for line in lines {
        ensure!(!stopped(), "Variant scan exceeded its deadline.");
        if let Some(budget) = budget {
            budget.plies(line.start_at)?;
        }
        if !follows_replacement(line, anchors, &shared)? {
            continue;
        }
        if let Some(budget) = budget {
            budget.plies(line.route.moves.len())?;
        }
        let route = std::sync::Arc::new(line.route.clone());
        walk_local(color, line, &shared, |position, board, movement, ply| {
            if chess::color_name(board.turn()) == color && !movement.is_empty() {
                record_local_reply(&mut replies, position.clone(), board, movement)?;
            }
            local
                .entry(position)
                .or_insert_with(|| (route.clone(), ply, chess::fen(board)));
            Ok(())
        })?;
    }
    Ok(Book {
        replies,
        shared,
        local,
        quarantined: retained_conflicts,
    })
}

fn limit_to_reply(route: &mut chess::Route, ply: usize) -> Result<()> {
    ensure!(ply < route.moves.len(), "Variant replacement is incomplete.");
    route.moves.truncate(ply + 1);
    Ok(())
}

#[derive(Serialize)]
pub(crate) struct Replacement {
    position: String,
    route: chess::Route,
    ply: usize,
    movement: String,
    alternate: String,
}

pub(crate) fn replacement_page(
    db: &Connection,
    variant: &str,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<(Vec<Replacement>, bool)> {
    let mut replacements = BTreeMap::new();
    let mut hidden = false;
    for mut line in lines(db, variant, stopped)?.into_iter().filter(|line| line.replaces) {
        let check = || {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            Ok(())
        };
        check()?;
        // Display the addressed reply through its saved route prefix.
        limit_to_reply(&mut line.route, line.start_at)?;
        if chess::route_crosses_positions(&line.route, withheld, &check)? {
            hidden = true;
            continue;
        }
        let board = chess::board_at(&line.route, line.start_at)?;
        let position = chess::position_id(&board);
        let alternate = chess::parse_move(&board, &line.route.moves[line.start_at])?;
        let movement = pgn_reader::SanPlus::from_move(board, alternate).to_string();
        let alternate = chess::uci(alternate);
        replacements.entry(position.clone()).or_insert(Replacement {
            position,
            movement,
            alternate,
            ply: line.start_at,
            route: line.route,
        });
    }
    Ok((replacements.into_values().collect(), hidden))
}

/// The published base suffix that follows a witnessed variant reentry.
/// The game and the authored line can reach the same position at different plies.
pub(crate) struct Inherited<'a> {
    pub variant: &'a str,
    pub line: &'a str,
    pub route: &'a chess::Route,
    pub base_ply: usize,
    pub game_ply: usize,
    pub start_at: usize,
}

/// Visit the effective local paths of linked repertoires for first-departure
/// recognition. A return to shared play ends local authorship. A later base
/// edit can invalidate a formerly reachable override or its approach.
pub(crate) fn visit_book_routes(
    db: &Connection,
    stopped: &dyn Fn() -> bool,
    mut visit: impl FnMut(&str, &str, chess::Route, Option<Inherited<'_>>) -> Result<()>,
) -> Result<()> {
    let budget = BranchCaptureBudget::new();
    let mut query = db.prepare(
        "SELECT id,base,color FROM opening_variant ORDER BY id LIMIT ?1",
    )?;
    let rows = query.query([budget.scope_lookahead()])?;
    visit_book_rows(db, stopped, &budget, rows, BookProjection::Paths(&mut visit))
}

/// Paste review needs only this side's live branches. Seek each published
/// base through (base,color,name) before charging or hydrating any variant.
pub(crate) fn visit_color_book_routes(
    db: &Connection,
    color: &str,
    stopped: &dyn Fn() -> bool,
    mut visit: impl FnMut(chess::Route, usize) -> Result<()>,
) -> Result<()> {
    let bases = catalog::repertoire_ids_for_color(db, color)?;
    ensure!(bases.len() <= catalog::REPERTOIRE_PAGE, crate::optional_read::Unavailable);
    let budget = BranchCaptureBudget::new();
    let mut query = db.prepare(
        "SELECT id,base,color FROM opening_variant WHERE base=?1 AND color=?2 LIMIT ?3",
    )?;
    for base in bases {
        ensure!(!stopped(), crate::optional_read::Unavailable);
        let rows = query.query((base, color, budget.scope_lookahead()))?;
        visit_book_rows(db, stopped, &budget, rows, BookProjection::Positions(&mut visit))?;
    }
    Ok(())
}

enum BookProjection<'a> {
    Positions(&'a mut dyn FnMut(chess::Route, usize) -> Result<()>),
    Paths(&'a mut dyn FnMut(&str, &str, chess::Route, Option<Inherited<'_>>) -> Result<()>),
}

fn visit_book_rows(
    db: &Connection,
    stopped: &dyn Fn() -> bool,
    budget: &BranchCaptureBudget,
    mut rows: rusqlite::Rows<'_>,
    mut projection: BookProjection<'_>,
) -> Result<()> {
    while let Some(row) = rows.next()? {
        budget.scopes(1)?;
        ensure!(!stopped(), crate::optional_read::Unavailable);
        let id = row.get_ref(0)?.as_str()?;
        let base = row.get_ref(1)?.as_str()?;
        let color = row.get_ref(2)?.as_str()?;
        let local = lines(db, id, stopped)?;
        for line in &local {
            budget.plies(line.route.moves.len())?;
        }
        let anchors = explicit_replies(color, &local)?;
        if anchors.is_empty() {
            continue;
        }
        let book = match resolve_lines(db, base, color, &local, &anchors, stopped, Some(budget)) {
            Ok(book) => book,
            Err(error) if error.is::<UnreachableOverride>() => continue,
            Err(error) => return Err(error),
        };
        let mut rejoins = BTreeMap::<String, Vec<chess::Route>>::new();
        let mut replacements = BTreeMap::<String, BTreeMap<Vec<String>, Option<String>>>::new();
        for mut line in local {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            budget.plies(line.start_at + 2 * line.route.moves.len())?;
            if !follows_replacement(&line, &anchors, &book.shared)? {
                continue;
            }
            let end = walk_local(color, &line, &book.shared, |_, _, _, _| Ok(()))?;
            if end <= line.start_at {
                continue;
            }
            line.route.moves.truncate(end);
            let scope = book.scope(&line.route, color);
            // Rejoining a base adds no position edges. Only path consumers
            // need anchor walks, named witnesses or generated continuations.
            let visit = match &mut projection {
                BookProjection::Positions(emit) => {
                    if matches!(scope, Ok(Scope::Shared(_) | Scope::Variant(_))) {
                        emit(line.route, line.start_at)?;
                    }
                    continue;
                }
                BookProjection::Paths(visit) => visit,
            };
            let endpoint = match scope {
                Ok(Scope::Shared(_)) => {
                    budget.plies(end)?;
                    let key = chess::position_id(&chess::board_at(&line.route, end)?);
                    book.shared.contains_key(&key).then_some(key)
                }
                Ok(Scope::Variant(_)) => None,
                _ => continue,
            };
            if let Some(key) = &endpoint {
                rejoins.entry(key.clone()).or_default().push(line.route.clone());
            }
            // Index the verified local segment following its actual anchor.
            // Separate continuation saves may extend the same replacement.
            budget.plies(end)?;
            let mut anchor = None;
            walk(&line.route, |board, movement, ply| {
                if ply > line.start_at {
                    return Ok(false);
                }
                let key = chess::position_id(board);
                if anchors.get(&key).is_some_and(|reply| reply.movement == movement) {
                    anchor = Some((key, ply));
                }
                Ok(true)
            })?;
            if let Some((key, ply)) = anchor {
                replacements.entry(key).or_default().insert(line.route.moves[ply..].to_vec(), endpoint);
            }
            visit(id, color, line.route, None)?;
        }
        let BookProjection::Paths(visit) = &mut projection else { continue };
        if rejoins.is_empty() {
            continue;
        }
        // Index only witnessed entrances into retained shared play. Keep
        // each named route once even when it contains several entrances.
        struct Suffix {
            line: String,
            route: chess::Route,
            start_at: usize,
            end: usize,
            replacement: Option<String>,
        }
        let mut suffixes = BTreeMap::<String, Vec<(usize, std::sync::Arc<Suffix>)>>::new();
        let complete = catalog::visit_named_authored_routes(db, base, color, stopped, |line, route, start_at| {
            budget.plies(route.moves.len())?;
            let mut joins = Vec::new();
            let mut replacement = None;
            let mut end = route.moves.len();
            walk(&route, |board, movement, ply| {
                ensure!(!stopped(), crate::optional_read::Unavailable);
                let key = chess::position_id(board);
                if anchors.contains_key(&key) {
                    replacement = replacements.contains_key(&key).then_some(key);
                    end = ply;
                    return Ok(false);
                }
                // Match the published path. Coverage checks held decisions
                // as it traverses them. Only active cards can own a miss.
                if !movement.is_empty() && rejoins.contains_key(&key) {
                    joins.push((key, ply));
                }
                Ok(true)
            })?;
            let suffix = std::sync::Arc::new(Suffix {
                line: line.to_owned(), route, start_at, end, replacement,
            });
            for (key, ply) in joins {
                suffixes.entry(key).or_default().push((ply, suffix.clone()));
            }
            Ok(())
        })?;
        ensure!(complete, crate::optional_read::Unavailable);

        // Each transition consumes at least one actual move. Charge generated
        // paths before allocation and never expand beyond a legal game length.
        let mut pending: Vec<_> = rejoins.into_iter().flat_map(|(key, prefixes)| {
            prefixes.into_iter().map(move |path| (key.clone(), path))
        }).collect();
        let mut seen = BTreeSet::new();
        let mut extended = BTreeSet::new();
        while let Some((key, prefix)) = pending.pop() {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            let game_ply = prefix.moves.len();
            if game_ply >= chess::MAX_PLIES
                || !seen.insert((key.clone(), prefix.fen.clone(), prefix.moves.clone()))
            {
                continue;
            }
            let Some(entries) = suffixes.get(&key) else { continue };
            for (base_ply, source) in entries {
                ensure!(!stopped(), crate::optional_read::Unavailable);
                let end = source.end.min(*base_ply + chess::MAX_PLIES - game_ply);
                budget.plies(game_ply + end - *base_ply)?;
                let mut path = prefix.clone();
                path.moves.extend_from_slice(&source.route.moves[*base_ply..end]);
                if end == source.end && path.moves.len() < chess::MAX_PLIES
                    && let Some(anchor) = &source.replacement
                    && extended.insert((path.fen.clone(), path.moves.clone()))
                {
                    for (tail, endpoint) in &replacements[anchor] {
                        ensure!(!stopped(), crate::optional_read::Unavailable);
                        let count = tail.len().min(chess::MAX_PLIES - path.moves.len());
                        budget.plies(path.moves.len() + count)?;
                        let mut local = path.clone();
                        local.moves.extend_from_slice(&tail[..count]);
                        if local.moves.len() < chess::MAX_PLIES && let Some(endpoint) = endpoint {
                            pending.push((endpoint.clone(), local.clone()));
                        }
                        visit(id, color, local, None)?;
                    }
                }
                visit(base, color, path, Some(Inherited {
                    variant: id, line: &source.line, route: &source.route, base_ply: *base_ply,
                    game_ply, start_at: source.start_at,
                }))?;
            }
        }
    }
    Ok(())
}

/// Emit only effective, explicitly published overrides through their exact route prefixes.
pub(crate) fn visit_study_overrides(
    db: &Connection,
    base: &str,
    color: &str,
    stopped: &dyn Fn() -> bool,
    budget: &BranchCaptureBudget,
    mut visit: impl FnMut(&str, chess::Route, usize) -> Result<()>,
) -> Result<()> {
    let mut query = db.prepare(
        "SELECT id FROM opening_variant WHERE base=?1 AND color=?2 ORDER BY id LIMIT ?3",
    )?;
    let variants = query
        .query_map((base, color, budget.scope_lookahead()), |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    budget.scopes(variants.len())?;
    for variant in variants {
        ensure!(!stopped(), "Opening branch preparation expired");
        let variant_lines = lines(db, &variant, stopped)?;
        for line in variant_lines.iter().filter(|line| line.replaces) {
            budget.plies(line.start_at)?;
        }
        let anchors = explicit_replies(color, &variant_lines)?;
        if anchors.is_empty() {
            continue;
        }
        let book = match resolve_lines(
            db,
            base,
            color,
            &variant_lines,
            &anchors,
            stopped,
            Some(budget),
        ) {
            Ok(book) => book,
            // A later base edit can make a previously published override unavailable.
            Err(error) if error.is::<UnreachableOverride>() => continue,
            Err(error) => return Err(error),
        };
        for line in variant_lines.into_iter().filter(|line| line.replaces) {
            let mut route = line.route;
            let ply = line.start_at;
            route.moves.truncate(ply + 1);
            budget.plies(ply + route.moves.len())?;
            let position = chess::position_id(&chess::board_at(&route, ply)?);
            if book
                .replies
                .get(&position)
                .is_some_and(|reply| reply.movement == route.moves[ply])
                && !matches!(book.scope(&route, color), Ok(Scope::Unowned) | Err(_))
            {
                visit(&variant, route, ply)?;
            }
        }
    }
    Ok(())
}

pub fn removal(
    db: &Connection,
    variant: &str,
    target: &str,
    alternate: &str,
    stopped: &dyn Fn() -> bool,
    mut authorize: impl FnMut(&chess::Route) -> Result<()>,
) -> Result<Vec<String>> {
    let check = || {
        ensure!(!stopped(), crate::optional_read::Unavailable);
        Ok(())
    };
    let mut moves = BTreeMap::new();
    for mut line in lines(db, variant, stopped)?.into_iter().filter(|line| line.replaces) {
        check()?;
        limit_to_reply(&mut line.route, line.start_at)?;
        let board = chess::board_at(&line.route, line.start_at)?;
        let position = chess::position_id(&board);
        if position == target {
            authorize(&line.route)?;
        }
        let movement = chess::parse_move(&board, &line.route.moves[line.start_at])?;
        moves.entry(position).or_insert_with(|| chess::uci(movement));
    }

    let mut query = db.prepare(
        "SELECT id,route,start_at FROM opening_variant_line WHERE variant=?1 AND archived=0 AND first_epoch<=(SELECT published_epoch FROM opening_variant WHERE id=?1) AND (last_epoch IS NULL OR last_epoch>(SELECT published_epoch FROM opening_variant WHERE id=?1))"
    )?;
    let mut rows = query.query([variant])?;
    let mut removed = Vec::new();
    loop {
        check()?;
        let Some(row) = rows.next()? else {
            break;
        };
        let mut route: chess::Route = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        let start_at: usize = row.get(2)?;
        limit_to_reply(&mut route, start_at)?;
        let mut owner = None;
        walk(&route, |board, movement, ply| {
            check()?;
            if ply > start_at {
                return Ok(false);
            }
            let position = chess::position_id(board);
            if moves.get(&position).is_some_and(|saved| saved == movement) {
                owner = Some(position);
            }
            Ok(true)
        })?;
        if owner.as_deref() == Some(target) {
            authorize(&route)?;
            removed.push(row.get(0)?);
        }
    }
    ensure!(moves.get(target).map(String::as_str) == Some(alternate), catalog::Stale);
    Ok(removed)
}

#[cfg(test)]
pub fn archive_lines(db: &Connection, variant: &str, selected: &[String]) -> Result<()> {
    let changed = db.execute(
        "UPDATE opening_variant_line SET archived=1 WHERE variant=?1 AND archived=0
         AND first_epoch<=(SELECT published_epoch FROM opening_variant WHERE id=?1) AND (last_epoch IS NULL OR last_epoch>(SELECT published_epoch FROM opening_variant WHERE id=?1)) AND id IN (SELECT value FROM json_each(?2))",
        (variant, serde_json::to_string(selected)?),
    )?;
    ensure!(changed == selected.len(), catalog::Stale);
    db.execute(
        "UPDATE opening_variant SET revision=revision+1 WHERE id=?1",
        [variant],
    )?;
    Ok(())
}
#[cfg(test)]
pub fn prepare_line(
    db: &Connection,
    base: &str,
    color: &str,
    variant: &str,
    line: Line,
    stopped: &dyn Fn() -> bool,
) -> Result<(Line, bool)> {
    let (mut prepared, shared_reentry) = prepare_lines(db, base, color, variant, vec![line], false, stopped)?;
    Ok((prepared.pop().expect("one prepared line"), shared_reentry))
}

pub(crate) fn prepare_lines(
    db: &Connection,
    base: &str,
    color: &str,
    variant: &str,
    mut incoming: Vec<Line>,
    require_inherited_tail: bool,
    stopped: &dyn Fn() -> bool,
) -> Result<(Vec<Line>, bool)> {
    let mut current = lines(db, variant, stopped)?;
    current.extend(incoming.iter().cloned());
    let anchors = explicit_replies(color, &current)?;
    let book = resolve_lines(db, base, color, &current, &anchors, stopped, None)?;
    let mut shared_reentry = false;
    for line in &mut incoming {
        ensure!(follows_replacement(line, &anchors, &book.shared)?, UnownedScope);
        let end = walk_local(color, line, &book.shared, |_, _, _, _| Ok(()))?;
        ensure!(line.start_at < end, "This continuation begins in the shared repertoire.");
        if require_inherited_tail && end < line.route.moves.len() {
            chess::visit_route(&line.route, |ply, board, movement| {
                if ply >= end && chess::color_name(board.turn()) == color {
                    let position = chess::position_id(board);
                    ensure!(book.replies.get(&position).is_some_and(|reply| reply.movement == chess::uci(movement)),
                        "The continuation rejoins the shared repertoire and adds or changes a reply there. Review the shared tail in the base repertoire before saving.");
                }
                Ok(())
            })?;
        }
        shared_reentry |= end < line.route.moves.len();
        line.route.moves.truncate(end);
    }
    Ok((incoming, shared_reentry))
}

#[cfg(test)]
pub fn insert_line(db: &Connection, variant: &str, line: &Line) -> Result<()> {
    insert_line_bounded(db, variant, line, catalog::ONLINE_WRITE_LIMIT)
}

pub(crate) fn variant_line_id(line: &Line, encoded: &str) -> String {
    chess::id(&["variant-line-v1", encoded, &line.start_at.to_string(), &line.replaces.to_string()])
}

#[cfg(test)]
pub(crate) fn insert_line_bounded(db: &Connection, variant: &str, line: &Line, budget: usize) -> Result<()> {
    let color: String = db.query_row("SELECT color FROM opening_variant WHERE id=?1", [variant], |row| row.get(0))?;
    let positions = local_reply_addresses(line, &color)?;
    let encoded = serde_json::to_string(&line.route)?;
    let id = variant_line_id(line, &encoded);
    let archived: Option<bool> = db.query_row(
        "SELECT archived FROM opening_variant_line WHERE variant=?1 AND id=?2",
        (variant, &id), |row| row.get(0),
    ).optional()?;
    if archived == Some(false) { return Ok(()); }
    // Insertion/restoration, variant revision, coverage revision and Study branch basis.
    let mut writes = 4;
    if archived.is_none() {
        writes += positions.len();
    } else {
        let mut exists = db.prepare_cached("SELECT 1 FROM opening_variant_position WHERE variant=?1 AND position=?2 AND line=?3")?;
        for position in &positions {
            if !exists.exists((variant, position, &id))? { writes += 1; }
        }
    }
    ensure!(writes <= budget, catalog::OverBudget);
    if db.execute(
        "INSERT INTO opening_variant_line(variant,id,route,start_at,replaces) VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(variant,id) DO UPDATE SET archived=0 WHERE archived=1",
        (variant, &id, encoded, line.start_at, line.replaces),
    )? != 0
    {
        index_local_replies(db, &id, variant, positions)?;
        db.execute(
            "UPDATE opening_variant SET revision=revision+1 WHERE id=?1",
            [variant],
        )?;
    }
    Ok(())
}

impl Book {
    pub fn shared_fens(&self) -> impl Iterator<Item = &str> {
        self.shared.values().map(|(_, _, fen)| fen.as_str())
    }

    pub fn local_fens(&self) -> impl Iterator<Item = &str> {
        self.local.values().map(|(_, _, fen)| fen.as_str())
    }

    pub fn shared_fen(&self, position: &str) -> Option<&str> {
        self.shared.get(position).map(|(_, _, fen)| fen.as_str())
    }
    /// Follow the effective replies, carrying ownership only after reaching a
    /// shared or local position supported by an authored route.
    pub fn scope(&self, route: &chess::Route, color: &str) -> Result<Scope> {
        self.walk_scope(route, color, |_, _| Ok(()))
    }

    /// Validate the recorded learner decisions and the still-open destination
    /// against this effective linked repertoire. The prefix before the scan
    /// root establishes scope but is not part of the forecast decision path.
    pub(crate) fn validate_forecast_gap(
        &self,
        lead: &chess::Route,
        scan_start: usize,
        color: &str,
        variant_owned: bool,
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        let scope = self.scope(lead, color).map_err(|_| catalog::Stale)?;
        ensure!(matches!(scope, Scope::Shared(_)) && !variant_owned
            || matches!(scope, Scope::Variant(_)) && variant_owned, catalog::Stale);
        let target = chess::position_id(&chess::board_at(lead, lead.moves.len())?);
        ensure!(!self.replies.contains_key(&target) && !self.quarantined.contains(&target), catalog::Stale);
        chess::visit_route(lead, |ply, board, movement| {
            ensure!(!stopped(), crate::optional_read::Unavailable);
            if ply >= scan_start && chess::color_name(board.turn()) == color {
                ensure!(self.replies.get(&chess::position_id(board))
                    .is_some_and(|reply| reply.movement == chess::uci(movement)), catalog::Stale);
            }
            Ok(())
        })
    }

    pub fn require_shared_replies(
        &self,
        route: &chess::Route,
        color: &str,
        start_at: usize,
    ) -> Result<()> {
        self.walk_scope(route, color, |ply, scope| {
            ensure!(
                ply < start_at || matches!(scope, Scope::Shared(_)),
                "This continuation enters the variant. Save the shared segment first."
            );
            Ok(())
        })?;
        Ok(())
    }

    fn walk_scope(
        &self,
        route: &chess::Route,
        color: &str,
        mut learner_reply: impl FnMut(usize, &Scope) -> Result<()>,
    ) -> Result<Scope> {
        let prefix = |route: &chess::Route, ply: usize| chess::Route {
            fen: route.fen.clone(),
            moves: route.moves[..ply].to_vec(),
        };
        let mut scope = Scope::Unowned;
        walk(route, |board, movement, ply| {
            let position = chess::position_id(board);
            if let Some((shared, ply, _)) = self.shared.get(&position) {
                scope = Scope::Shared(prefix(shared, *ply));
            } else if let Some((local, ply, _)) = self.local.get(&position) {
                scope = Scope::Variant(prefix(local, *ply));
            }
            if !movement.is_empty() {
                if chess::color_name(board.turn()) == color {
                    learner_reply(ply, &scope)?;
                    if let Some(reply) = self.replies.get(&position) {
                        ensure!(
                            reply.movement == movement,
                            "The starting line uses a different repertoire reply here."
                        );
                    }
                }
                if let Scope::Shared(witness) | Scope::Variant(witness) = &mut scope {
                    witness.moves.push(movement.into());
                }
            }
            Ok(true)
        })?;
        Ok(scope)
    }
}

#[derive(Debug)]
pub struct DatasetChanged;

impl std::fmt::Display for DatasetChanged {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str("This variant command belongs to a different Tempo dataset.")
    }
}

impl std::error::Error for DatasetChanged {}

#[derive(Deserialize)]
pub struct Create {
    dataset: String,
    base: String,
    color: String,
    name: String,
}

pub async fn create(writer: crate::writer::Writer, input: Create) -> crate::http_result::ApiResult {
    let name = catalog::name(&input.name).map_err(ApiError)?.to_owned();
    let id = chess::id(&["opening-variant-v1", &input.base, &input.color, &name]);
    writer.foreground(move |db| {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure!(crate::db::dataset(&tx)? == input.dataset, DatasetChanged);
        catalog::existing_repertoire(&tx, &input.base, &input.color)?;
        tx.execute(
            "INSERT OR IGNORE INTO opening_variant(id,base,color,name)
             SELECT ?1,?2,?3,?4 WHERE (SELECT count(*) FROM opening_variant WHERE base=?2 AND color=?3)<128",
            (&id, &input.base, &input.color, &name),
        )?;
        let revision = revision(&tx, &input.base, &input.color, &id)?;
        tx.commit()?;
        Ok(serde_json::json!({"id":id,"name":name,"revision":revision,"dataset":input.dataset}))
    }).await.map(axum::Json).map_err(crate::http_result::ApiError)
}

pub async fn load(
    database: std::path::PathBuf,
    base: String,
    color: String,
    query: ListQuery,
) -> crate::http_result::ViewResult {
    crate::optional_read::read(
        crate::optional_read::Reader::VariantList,
        database,
        move |db| {
            let tx = db.transaction()?;
            let dataset = query.check_dataset(&tx)?;
            Ok(serde_json::json!({"dataset":dataset,"variants":list(&tx,&base,&color)?}))
        },
    )
    .await
    .map(crate::json_view::json_view)
    .map_err(crate::http_result::ApiError)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    fn route(pgn: &str) -> Result<chess::Route> {
        Ok(chess::parse_gap_pgn(pgn)?.main)
    }

    fn save_base(db: &Connection, base: Option<&str>, pgn: &str) -> Result<String> {
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: "Italian".into(),
                color: "white".into(),
                route: route(pgn)?,
                start_at: 0,
            },
            base,
        )
    }

    fn canonical(pgn: &str) -> Result<String> {
        let route = route(pgn)?;
        Ok(chess::position_id(&chess::board_at(
            &route,
            route.moves.len(),
        )?))
    }

    #[test]
    fn linked_variant_keeps_shared_replies_and_cuts_only_the_replaced_branch() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("variants.sqlite");
        let db = Database::predecessor(&path, 64)?;
        let base = save_base(&db, None, "1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6 4. d3")?;
        save_base(&db, Some(&base), "1. e4 e5 2. Nf3 d6 3. d4")?;
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::open(&path)?;
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES('ruy',?1,'white','Ruy Lopez')",
            [&base],
        )?;
        let line = Line {
            route: route("1. e4 e5 2. Nf3 Nc6 3. Bb5")?,
            start_at: 4,
            replaces: true,
        };
        let before = db.total_changes();
        let (line, _) = prepare_line(&db, &base, "white", "ruy", line, &|| false)?;
        insert_line(&db, "ruy", &line)?;
        assert_eq!(db.total_changes() - before, 5); // Line, indexed reply, two revisions, branch dirtiness.
        let book = resolve(&db, &base, "white", "ruy", &|| false)?;
        let fork = canonical("1. e4 e5 2. Nf3 Nc6")?;
        assert_eq!(book.replies[&fork].movement, "f1b5");
        assert!(book.local.contains_key(&fork));
        let italian = catalog::current_opening_reply(&db, &base, &fork)?.unwrap();
        assert_eq!(italian.answers, r#"["f1c4"]"#);
        assert!(
            !book
                .replies
                .contains_key(&canonical("1. e4 e5 2. Nf3 Nc6 3. Bc4 Nf6")?)
        );
        let philidor = canonical("1. e4 e5 2. Nf3 d6")?;
        assert_eq!(book.replies[&philidor].movement, "d2d4");
        assert!(book.shared.contains_key(&philidor));
        assert!(matches!(
            book.scope(&route("1. e4 e5 2. Nf3 Nc6 3. Bb5 a6")?, "white")?,
            Scope::Variant(_)
        ));
        assert!(matches!(
            book.scope(&route("1. e4 e5 2. Nf3 d6 3. d4 exd4")?, "white")?,
            Scope::Shared(_)
        ));
        let prior = basis(&db, &base, "white", "ruy")?;
        save_base(&db, Some(&base), "1. e4 e5 2. Nf3 d6 3. d4 exd4 4. Nxd4")?;
        assert_ne!(basis(&db, &base, "white", "ruy")?, prior);
        let refreshed = resolve(&db, &base, "white", "ruy", &|| false)?;
        assert_eq!(
            refreshed.replies[&canonical("1. e4 e5 2. Nf3 d6 3. d4 exd4")?].movement,
            "f3d4"
        );
        assert_eq!(
            db.pragma_query_value(None, "quick_check", |row| row.get::<_, String>(0))?,
            "ok"
        );
        Ok(())
    }

    #[test]
    fn queens_gambit_variant_inherits_the_london_englund_reply() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = Database::init(&root.path().join("englund.sqlite"))?;
        let base = save_base(&db, None, "1. d4 d5 2. Bf4")?;
        save_base(&db, Some(&base), "1. d4 e5 2. dxe5")?;
        db.execute("INSERT INTO opening_variant(id,base,color,name) VALUES('qg',?1,'white','Queen''s Gambit')", [&base])?;
        let line = Line {
            route: route("1. d4 d5 2. c4")?,
            start_at: 2,
            replaces: true,
        };
        let (line, _) = prepare_line(&db, &base, "white", "qg", line, &|| false)?;
        insert_line(&db, "qg", &line)?;
        let book = resolve(&db, &base, "white", "qg", &|| false)?;
        assert_eq!(book.replies[&canonical("1. d4 d5")?].movement, "c2c4");
        let englund = canonical("1. d4 e5")?;
        assert_eq!(book.replies[&englund].movement, "d4e5");
        assert!(book.shared.contains_key(&englund));
        Ok(())
    }

    #[test]
    fn reaches_shared_coverage_by_transposition() -> Result<()> {
        let root = tempfile::tempdir()?;
        let db = Database::init(&root.path().join("transpositions.sqlite"))?;
        let base = save_base(&db, None, "1. Nf3 d5 2. g3 c5 3. Bg2")?;
        save_base(&db, Some(&base), "1. Nf3 c5 2. c4 Nc6 3. Nc3")?;
        db.execute(
            "INSERT INTO opening_variant(id,base,color,name) VALUES('v',?1,'white','Variant')",
            [&base],
        )?;
        let line = Line {
            route: route("1. Nf3 c5 2. g3 d5")?,
            start_at: 2,
            replaces: true,
        };
        let (line, _) = prepare_line(&db, &base, "white", "v", line, &|| false)?;
        insert_line(&db, "v", &line)?;
        let book = resolve(&db, &base, "white", "v", &|| false)?;
        let position = canonical("1. Nf3 c5 2. g3 d5")?;
        assert_eq!(book.replies[&position].movement, "f1g2");
        let Scope::Shared(witness) = book.scope(&line.route, "white")? else {
            anyhow::bail!("Expected a shared transposition");
        };
        assert_eq!(witness, route("1. Nf3 d5 2. g3 c5")?);
        let independent = Line {
            route: route("1. Nf3 c5 2. g3 d5 3. d3")?,
            start_at: 4,
            replaces: true,
        };
        let (independent, _) = prepare_line(&db, &base, "white", "v", independent, &|| false)?;
        insert_line(&db, "v", &independent)?;
        let removed = removal(&db, "v", &canonical("1. Nf3 c5")?, "g2g3", &|| false, |_| Ok(()))?;
        assert_eq!(removed.len(), 1);
        archive_lines(&db, "v", &removed)?;
        let book = resolve(&db, &base, "white", "v", &|| false)?;
        assert_eq!(book.replies[&position].movement, "d2d3");
        Ok(())
    }
}
