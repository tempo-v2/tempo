//! Bounded pages of current authored inputs for Queue preparation.

use crate::catalog::MAX_PUBLISHED_ROUTE_BYTES;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

const PAGE: usize = 16;
pub(crate) const STUDY_ROUTE_PAGE: usize = 32;

pub(crate) fn scopes_after(
    db: &Connection,
    after: Option<&(String, String)>,
) -> Result<Vec<(String, String)>> {
    let mut stmt = db.prepare_cached(
        "SELECT repertoire,color FROM opening_catalog_head
         WHERE (repertoire,color)>(?1,?2) ORDER BY repertoire,color LIMIT ?3",
    )?;
    let (repertoire, color) = after.map_or(("", ""), |(r, c)| (r.as_str(), c.as_str()));
    let rows = stmt.query_map((repertoire, color, PAGE), |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) struct RouteRow {
    pub line: String,
    pub route: Option<String>,
    pub start_at: usize,
}

/// Address one published membership through the full current scope key.
/// The ordered joins prevent retired generations from multiplying work.
pub(crate) fn exact_route(
    db: &Connection, repertoire: &str, color: &str, line: &str, byte_limit: usize,
) -> Result<Option<RouteRow>> {
    Ok(db.query_row(
        "SELECT m.line,CASE WHEN octet_length(o.canonical_route)<=?4 THEN o.canonical_route END,o.start_at
         FROM opening_catalog_head h
         CROSS JOIN opening_catalog_line m ON (m.repertoire,m.color,m.generation,m.line)=(h.repertoire,h.color,h.generation,?3)
         CROSS JOIN openings o ON o.id=m.line
         WHERE (h.repertoire,h.color)=(?1,?2)",
        (repertoire, color, line, byte_limit),
        |row| Ok(RouteRow { line: row.get(0)?, route: row.get(1)?, start_at: row.get(2)? }),
    ).optional()?)
}

pub(crate) fn routes_after(
    db: &Connection,
    repertoire: &str,
    color: &str,
    after: &str,
    exact: Option<&str>,
    byte_limit: usize,
) -> Result<Vec<RouteRow>> {
    if let Some(line) = exact {
        return Ok(exact_route(db, repertoire, color, line, byte_limit)?.into_iter().collect());
    }
    let sql = "SELECT id,CASE WHEN octet_length(route)<=?4 THEN route END,start_at
         FROM active_opening_routes WHERE (repertoire_id,color)=(?1,?2) AND id>?3
         ORDER BY id LIMIT ?5";
    let mut stmt = db.prepare_cached(sql)?;
    let decode = |row: &rusqlite::Row<'_>| {
        Ok(RouteRow {
            line: row.get(0)?,
            route: row.get(1)?,
            start_at: row.get(2)?,
        })
    };
    let rows = stmt.query_map((repertoire, color, after, byte_limit, PAGE), decode)?;
    let mut page = Vec::new();
    let mut remaining = byte_limit;
    for row in rows {
        let row = row?;
        let size = row.route.as_ref().map_or(0, String::len);
        if !page.is_empty() && size > remaining { break; }
        remaining = remaining.saturating_sub(size);
        page.push(row);
    }
    Ok(page)
}

pub(crate) struct StudyRoutes {
    pub routes: Vec<RouteRow>,
    pub examined: usize,
    pub budget_exhausted: bool,
    pub next: Option<String>,
}

/// Catalog route candidates for one current reply. Check current publication
/// after bounding the addressed references, with a cursor even for archived pages.
pub(crate) fn study_routes(
    db: &Connection,
    card: &str,
    repertoire: &str,
    color: &str,
    exact: Option<&str>,
    after: &str,
    limit: usize,
    remaining: &mut usize,
) -> Result<StudyRoutes> {
    let limit = limit.min(STUDY_ROUTE_PAGE);
    if let Some(line) = exact {
        let overhead = std::mem::size_of::<RouteRow>() + line.len();
        let Some(budget) = remaining.checked_sub(overhead) else {
            return Ok(StudyRoutes { routes: Vec::new(), examined: 0, budget_exhausted: true, next: None });
        };
        let Some(row) = exact_route(db, repertoire, color, line, budget)? else {
            return Ok(StudyRoutes { routes: Vec::new(), examined: 0, budget_exhausted: false, next: None });
        };
        if row.route.is_none() {
            return Ok(StudyRoutes { routes: Vec::new(), examined: 1, budget_exhausted: true, next: None });
        }
        *remaining = budget - row.route.as_ref().map_or(0, String::len);
        return Ok(StudyRoutes { routes: vec![row], examined: 1, budget_exhausted: false, next: None });
    }
    // Page the reference addresses first. Even an entirely archived page
    // consumes its probe allowance and advances to its last examined key.
    let sql = "WITH refs AS MATERIALIZED (
            SELECT line FROM opening_reply_line WHERE card=?1 AND line>?5
            ORDER BY line LIMIT ?6
         )
         SELECT refs.line,CASE WHEN octet_length(o.canonical_route)<=?4 THEN o.canonical_route END,
                o.start_at,m.line IS NOT NULL
         FROM refs CROSS JOIN opening_catalog_head h
         LEFT JOIN opening_catalog_line m ON (m.repertoire,m.color,m.generation,m.line)=(h.repertoire,h.color,h.generation,refs.line)
         LEFT JOIN openings o ON o.id=m.line
         WHERE (h.repertoire,h.color)=(?2,?3)
         ORDER BY refs.line";
    let mut stmt = db.prepare_cached(sql)?;
    let mut rows = stmt.query((card, repertoire, color, *remaining, after, limit))?;
    let mut routes = Vec::new();
    let mut examined = 0;
    let mut last = None;
    while let Some(row) = rows.next()? {
        examined += 1;
        let line = row.get_ref(0)?.as_str()?;
        let route = row.get_ref(1)?.as_str().ok();
        let bytes = std::mem::size_of::<RouteRow>() + line.len() + route.map_or(0, str::len);
        let Some(left) = remaining.checked_sub(bytes) else {
            return Ok(StudyRoutes { routes, examined, budget_exhausted: true, next: None });
        };
        *remaining = left;
        last = Some(line.to_owned());
        if row.get::<_, bool>(3)? {
            routes.push(RouteRow {
                line: line.to_owned(),
                route: route.map(str::to_owned),
                start_at: row.get(2)?,
            });
        }
    }
    let next = (examined == limit && limit != 0).then_some(last).flatten();
    Ok(StudyRoutes { routes, examined, budget_exhausted: false, next })
}

pub(crate) struct ReplyRow {
    pub card: String,
    pub position: String,
    pub answers: Option<String>,
    pub active: bool,
}

pub(crate) fn replies_after(
    db: &Connection,
    repertoire: &str,
    color: &str,
    after: &str,
) -> Result<Vec<ReplyRow>> {
    let mut stmt = db.prepare_cached(
        "WITH page AS MATERIALIZED (
             SELECT m.card,m.position,m.quarantined
             FROM opening_catalog_head h
             CROSS JOIN opening_catalog_reply m
               ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
             WHERE (h.repertoire,h.color)=(?1,?2) AND m.card>?3
             ORDER BY m.card LIMIT ?5)
         SELECT page.card,page.position,
                CASE WHEN page.quarantined=0 AND c.retired=0 AND octet_length(c.answers)<=?4 THEN c.answers END,
                page.quarantined=0 AND c.retired=0
         FROM page CROSS JOIN cards c ON c.id=page.card ORDER BY page.card",
    )?;
    let rows = stmt.query_map(
        (repertoire, color, after, MAX_PUBLISHED_ROUTE_BYTES, PAGE),
        |row| {
            Ok(ReplyRow {
                card: row.get(0)?,
                position: row.get(1)?,
                answers: row.get(2)?,
                active: row.get(3)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Page through the current scope's reply identities without reading route or answer text.
pub(crate) fn scope_cards_after(
    db: &Connection,
    repertoire: &str,
    color: &str,
    after: &str,
) -> Result<Vec<(String, bool)>> {
    let mut stmt = db.prepare_cached(
        "SELECT m.card,m.quarantined=0 AND m.repertoire<>''
         FROM opening_catalog_head h
         CROSS JOIN opening_catalog_reply m
           ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
         WHERE (h.repertoire,h.color)=(?1,?2) AND m.card>?3
         ORDER BY m.card LIMIT ?4",
    )?;
    let rows = stmt.query_map((repertoire, color, after, PAGE), |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}


/// An authored target can only witness preparation when its issued position
/// can be loaded and it agrees with the position on the published route.
pub(crate) fn issued_position_available(
    db: &Connection,
    card: &str,
    expected_position: &str,
    color: &str,
) -> Result<bool> {
    use pgn_reader::shakmaty::Position;
    const MAX_FEN_BYTES: usize = 256;
    let fen = db.query_row(
        "SELECT CASE WHEN octet_length(fen)<=?2 THEN fen END FROM cards WHERE id=?1",
        (card, MAX_FEN_BYTES),
        |row| Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned)),
    ).optional()?.flatten();
    let board = fen.as_deref().and_then(|fen| crate::chess::position(fen).ok());
    Ok(board.is_some_and(|board| {
        crate::chess::color_name(board.turn()) == color
            && crate::chess::position_id(&board) == expected_position
    }))
}

/// The canonical content is within its own limits, but this read must yield
/// until the caller can provide another preparation budget.
#[derive(Debug)]
pub(crate) struct RouteReadBudgetExceeded;

impl std::fmt::Display for RouteReadBudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opening route read exhausted the shared capture budget")
    }
}

impl std::error::Error for RouteReadBudgetExceeded {}

/// Return the published card authorizing this exact move, without loading notes or context.
pub(crate) fn route_reply(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
    movement: &str,
    remaining: &mut usize,
) -> Result<Option<String>> {
    let byte_limit = (*remaining).min(MAX_PUBLISHED_ROUTE_BYTES);
    let row: Option<(String, Option<String>, usize)> = db.query_row(
        "SELECT id,CASE WHEN octet_length(answers)<=?4 THEN answers END,octet_length(answers)
         FROM active_opening_position
         WHERE (repertoire_id,color,position_id)=(?1,?2,?3)",
        (repertoire, color, position, byte_limit),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    let Some((card, answers, size)) = row else { return Ok(None) };
    anyhow::ensure!(size <= MAX_PUBLISHED_ROUTE_BYTES, crate::catalog::RouteUnavailable);
    let answers = answers.ok_or(RouteReadBudgetExceeded)?;
    *remaining = remaining.checked_sub(answers.len() + card.len())
        .ok_or(RouteReadBudgetExceeded)?;
    let authorized = serde_json::from_str::<Vec<String>>(&answers).map_err(|_| crate::catalog::RouteUnavailable)?
        .iter().any(|answer| answer == movement);
    Ok(authorized.then_some(card))
}
