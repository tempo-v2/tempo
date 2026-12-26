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

fn current(db: &Connection, repertoire: &str, color: &str) -> Result<i64> {
    Ok(db.query_row("SELECT coalesce((SELECT generation FROM opening_catalog_head WHERE (repertoire,color)=(?1,?2)),0)",(repertoire,color),|r|r.get(0))?)
}

pub(crate) fn write(
    db: &Connection,
    repertoire: &str,
    color: &str,
    line: &str,
    edges: &[(String, String)],
    offset: usize,
) -> Result<()> {
    write_generation(
        db,
        repertoire,
        color,
        current(db, repertoire, color)?,
        line,
        edges,
        offset,
    )
}

pub(crate) fn copy(
    db: &Connection,
    line: &str,
    from: i64,
    to: i64,
    offset: usize,
    limit: usize,
) -> Result<()> {
    db.execute(
        "INSERT INTO opening_line_edge
      SELECT repertoire,color,position,movement,line,ply,?3 FROM opening_line_edge
      WHERE line=?1 AND generation=?2 AND ply>=?4 AND ply<?5
      ON CONFLICT(line,generation,ply) DO NOTHING",
        (line, from, to, offset, offset + limit),
    )?;
    Ok(())
}

pub(crate) fn write_generation(
    db: &Connection,
    repertoire: &str,
    color: &str,
    generation: i64,
    line: &str,
    edges: &[(String, String)],
    offset: usize,
) -> Result<()> {
    if edges.is_empty() {
        return Ok(());
    }
    let mut statement=db.prepare_cached("INSERT INTO opening_line_edge(repertoire,color,position,movement,line,ply,generation) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(line,generation,ply) DO NOTHING")?;
    for (index, (position, movement)) in edges.iter().enumerate() {
        statement.execute((
            repertoire,
            color,
            position,
            movement,
            line,
            offset + index,
            generation,
        ))?;
    }
    Ok(())
}

pub(crate) fn count(db: &Connection, repertoire: &str, color: &str, line: &str) -> Result<usize> {
    Ok(db.query_row(
        "SELECT coalesce((SELECT ply+1 FROM opening_line_edge WHERE line=?1 AND generation=?2 ORDER BY ply DESC LIMIT 1),0)",
        (line,current(db,repertoire,color)?),
        |row| row.get(0),
    )?)
}

fn published(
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
    let generation = current(db, repertoire, color)?;
    let mut edge = db.prepare_cached(if movement.is_some() {
        "SELECT e.line,e.ply FROM opening_line_edge e INDEXED BY opening_edge_move
         CROSS JOIN opening_catalog_line m USING(repertoire,color,generation,line)
         WHERE (e.repertoire,e.color,e.generation,e.position,e.movement)=(?1,?2,?3,?4,?6)
           AND e.line>?5 AND m.drill_path IS NOT NULL ORDER BY e.line,e.ply"
    } else {
        "SELECT e.line,e.ply FROM opening_line_edge e INDEXED BY opening_edge_at
         CROSS JOIN opening_catalog_line m USING(repertoire,color,generation,line)
         WHERE (e.repertoire,e.color,e.generation,e.position)=(?1,?2,?3,?4)
           AND e.line>?5 AND m.drill_path IS NOT NULL ORDER BY e.line,e.ply"
    })?;
    let mut protected = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM opening_line_edge INDEXED BY opening_edge_at
         WHERE (repertoire,color,generation,position,line)=(?1,?2,?3,?4,?5) AND movement<>'')",
    )?;
    let bindings = edge.parameter_count();
    let mut found = Vec::new();
    let mut lower = after.to_owned();
    while found.len() < limit {
        let args = rusqlite::params![repertoire, color, generation, position, lower, movement];
        let Some((id, ply)) = edge
            .query_row(&args[..bindings], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?))
            })
            .optional()?
        else {
            break;
        };
        lower = id.clone();
        let mut hidden = false;
        for blocked in withheld {
            if protected.query_row((repertoire, color, generation, blocked, &id), |r| {
                r.get::<_, bool>(0)
            })? {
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
    published(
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
    published(db, repertoire, color, position, movement, "", limit, &[])
}
