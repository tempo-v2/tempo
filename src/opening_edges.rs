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

// Intersect two ordered indexes by seeking to the other index's next key.
// Seeking from only one side would walk unrelated active routes or abandoned
// references. Both seeks run on the same snapshot under the caller's VM limit.
fn intersect(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
    movement: Option<&str>,
    after: &str,
    limit: usize,
    withheld: &[String],
) -> Result<Vec<(String, usize)>> {
    use rusqlite::OptionalExtension;
    let mut edge = db.prepare_cached(if movement.is_some() {
        "SELECT line,ply FROM opening_line_edge INDEXED BY opening_edge_move
         WHERE (repertoire,color,position,movement)=(?1,?2,?3,?5) AND line>=?4
         ORDER BY line,ply LIMIT 1"
    } else {
        "SELECT line,ply FROM opening_line_edge INDEXED BY opening_edge_at
         WHERE (repertoire,color,position)=(?1,?2,?3) AND line>=?4
         ORDER BY line,ply LIMIT 1"
    })?;
    let mut active = db.prepare_cached(
        "SELECT m.line,m.drill_path IS NOT NULL FROM opening_catalog_head h
         CROSS JOIN opening_catalog_line m
         ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
         WHERE (h.repertoire,h.color)=(?1,?2) AND m.line>=?3 ORDER BY m.line LIMIT 1",
    )?;
    let mut protected = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM opening_line_edge INDEXED BY opening_edge_at
         WHERE (repertoire,color,position,line)=(?1,?2,?3,?4) AND movement<>'')",
    )?;
    let bindings = edge.parameter_count();
    let mut found = Vec::new();
    let mut lower = after.to_owned();
    // SQLite BINARY order: appending NUL excludes the exact previous key
    // without dropping any longer id sharing its prefix.
    lower.push('\0');
    while found.len() < limit {
        let args = rusqlite::params![repertoire, color, position, lower, movement];
        let Some((id, ply)) = edge
            .query_row(&args[..bindings], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?))
            })
            .optional()?
        else {
            break;
        };
        let Some((current, available)) = active
            .query_row((repertoire, color, &id), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
            })
            .optional()?
        else {
            break;
        };
        lower = current;
        if id != lower {
            continue;
        }
        lower.push('\0');
        if !available {
            continue;
        }
        let mut hidden = false;
        for blocked in withheld {
            if protected.query_row((repertoire, color, blocked, &id), |r| r.get::<_, bool>(0))? {
                hidden = true;
                break;
            }
        }
        if !hidden {
            found.push((id, ply));
        }
    }
    Ok(found)
}

pub(crate) fn visible_support_after(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
    after: &str,
    limit: usize,
    withheld: &[String],
) -> Result<Vec<(String, usize)>> {
    intersect(
        db, repertoire, color, position, None, after, limit, withheld,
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
    intersect(db, repertoire, color, position, movement, "", limit, &[])
}
