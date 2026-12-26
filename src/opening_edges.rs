//! Indexed membership of published standard-start moves. The empty movement
//! records a reached terminal board and can never be offered as a move.
use crate::chess;
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;


pub(crate) const INSTALL: &str = include_str!("opening_edges.sql");
pub(crate) type Edges = Vec<(String, String)>;

pub(crate) fn prepare(route: &chess::Route, stopped: &dyn Fn() -> bool) -> Result<Edges> {
    let mut board = chess::position("")?;
    if route.fen != chess::fen(&board) {
        return Ok(vec![]);
    }
    ensure!(
        route.moves.len() <= chess::MAX_PLIES,
        "Oversized published route"
    );
    let mut edges = Vec::with_capacity(route.moves.len() + 1);
    for movement in &route.moves {
        ensure!(!stopped(), "Opening index preparation expired");
        let mv = chess::parse_move(&board, movement)?;
        ensure!(chess::uci(mv) == *movement, "Noncanonical published route");
        edges.push((chess::position_id(&board), movement.clone()));
        board.play_unchecked(mv);
    }
    edges.push((chess::position_id(&board), String::new()));
    Ok(edges)
}

pub(crate) fn write(
    db: &Connection,
    repertoire: &str,
    color: &str,
    line: &str,
    edges: &[(String, String)],
    offset: usize,
) -> Result<()> {
    if edges.is_empty() {
        return Ok(());
    }
    let mut statement=db.prepare_cached("INSERT INTO opening_line_edge(repertoire,color,position,movement,line,ply) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(line,ply) DO NOTHING")?;
    for (index, (position, movement)) in edges.iter().enumerate() {
        statement.execute((repertoire, color, position, movement, line, offset + index))?;
    }
    Ok(())
}

pub(crate) fn count(db: &Connection, line: &str) -> Result<usize> {
    Ok(db.query_row(
        "SELECT coalesce((SELECT ply+1 FROM opening_line_edge WHERE line=?1 ORDER BY ply DESC LIMIT 1),0)",
        [line],
        |row| row.get(0),
    )?)
}

// Drive every lookup from current membership. Historical and abandoned
// stage rows can share the exact same position and move without limit.
const LOOKUP: &str = "SELECT m.line,min(e.ply) FROM opening_catalog_head h
 CROSS JOIN opening_catalog_line m ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
 CROSS JOIN opening_line_edge e INDEXED BY opening_edge_at
 ON (e.repertoire,e.color,e.line)=(m.repertoire,m.color,m.line)
 WHERE (h.repertoire,h.color,e.position)=(?1,?2,?3) AND m.drill_path IS NOT NULL AND m.line>?4
 GROUP BY m.line ORDER BY m.line LIMIT ?5";
const EDGE: &str = "SELECT m.line,min(e.ply) FROM opening_catalog_head h
 CROSS JOIN opening_catalog_line m ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
 CROSS JOIN opening_line_edge e INDEXED BY opening_edge_move
 ON (e.repertoire,e.color,e.line)=(m.repertoire,m.color,m.line)
 WHERE (h.repertoire,h.color,e.position,e.movement)=(?1,?2,?3,?4) AND m.drill_path IS NOT NULL
 GROUP BY m.line ORDER BY m.line LIMIT ?5";

pub(crate) fn choices(db: &Connection, repertoire: &str, color: &str, position: &str) -> Result<Vec<String>> {
    let mut q = db.prepare_cached("SELECT DISTINCT e.movement FROM opening_catalog_head h
        CROSS JOIN opening_catalog_line m ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
        CROSS JOIN opening_line_edge e INDEXED BY opening_edge_at
        ON (e.repertoire,e.color,e.line)=(m.repertoire,m.color,m.line)
        WHERE (h.repertoire,h.color,e.position)=(?1,?2,?3) AND m.drill_path IS NOT NULL")?;
    Ok(q.query_map((repertoire,color,position), |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn support_after(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
    after: &str,
    limit: usize,
) -> Result<Vec<(String, usize)>> {
    let mut q = db.prepare_cached(LOOKUP)?;
    Ok(
        q.query_map((repertoire, color, position, after, limit), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?,
    )
}

pub(crate) fn support(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
    movement: Option<&str>,
    limit: usize,
) -> Result<Vec<(String, usize)>> {
    let Some(movement) = movement else {
        return support_after(db, repertoire, color, position, "", limit);
    };
    let mut q = db.prepare_cached(EDGE)?;
    Ok(
        q.query_map((repertoire, color, position, movement, limit), |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?,
    )
}
