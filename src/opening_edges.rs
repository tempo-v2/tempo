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

// Serialize reservation, checkpoint and publication on the owning writer.
// At most 64 unpublished lines can precede a published move. Even a route
// repeating the same position is skipped in one seek.
pub(crate) fn reserve(db: &Connection, repertoire: &str, color: &str, line: &str) -> Result<bool> {
    let generation = current(db, repertoire, color)?;
    let changed = db.execute(
        "INSERT INTO opening_edge_pending
        SELECT ?1,?2,?3,?4,unixepoch()+120
        WHERE (SELECT count(*) FROM opening_edge_pending
          WHERE (repertoire,color,generation)=(?1,?2,?3) AND line<>?4)<64
        ON CONFLICT(repertoire,color,generation,line) DO UPDATE SET expires=excluded.expires",
        (repertoire, color, generation, line),
    )?;
    Ok(changed == 1)
}

pub(crate) fn expired(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_edge_pending WHERE expires<=unixepoch())",
        [],
        |r| r.get(0),
    )?)
}

pub(crate) fn reclaim(db: &Connection) -> Result<()> {
    use rusqlite::OptionalExtension;
    let Some((rep,color,generation,line))=db.query_row(
        "SELECT repertoire,color,generation,line FROM opening_edge_pending WHERE expires<=unixepoch() ORDER BY expires LIMIT 1",[],
        |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,String>(3)?))).optional()? else {return Ok(())};
    let key = (&rep, &color, generation, &line);
    let published: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_catalog_line
        WHERE (repertoire,color,generation,line)=(?1,?2,?3,?4))",
        key,
        |r| r.get(0),
    )?;
    // Keep a contiguous prefix for a later resume. A concurrent reactivation
    // is serialized by this transaction and preserves the entire live line.
    if !published
        && db.execute(
            "DELETE FROM opening_line_edge WHERE (line,generation,ply) IN (
        SELECT line,generation,ply FROM opening_line_edge WHERE line=?1 AND generation=?2
        ORDER BY ply DESC LIMIT 126)",
            (&line, generation),
        )? == 126
    {
        return Ok(());
    }
    db.execute(
        "DELETE FROM opening_edge_pending WHERE (repertoire,color,generation,line)=(?1,?2,?3,?4)",
        key,
    )?;
    Ok(())
}

pub(crate) struct SupportPage {
    pub lines: Vec<(String, usize)>,
    // Server-only seek key. May address a protected or unpublished line.
    pub resume_after: Option<String>,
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
    mut remaining: usize,
    stopped: &dyn Fn() -> bool,
) -> Result<SupportPage> {
    use rusqlite::OptionalExtension;
    let generation = current(db, repertoire, color)?;
    let mut edge = db.prepare_cached(if movement.is_some() {
        "SELECT e.line,e.ply,EXISTS(SELECT 1 FROM opening_catalog_line m
         WHERE (m.repertoire,m.color,m.generation,m.line)=(?1,?2,?3,e.line)
           AND m.drill_path IS NOT NULL) FROM opening_line_edge e INDEXED BY opening_edge_move
         WHERE (e.repertoire,e.color,e.generation,e.position,e.movement)=(?1,?2,?3,?4,?6)
           AND e.line>?5 ORDER BY e.line,e.ply LIMIT 1"
    } else {
        "SELECT e.line,e.ply,EXISTS(SELECT 1 FROM opening_catalog_line m
         WHERE (m.repertoire,m.color,m.generation,m.line)=(?1,?2,?3,e.line)
           AND m.drill_path IS NOT NULL) FROM opening_line_edge e INDEXED BY opening_edge_at
         WHERE (e.repertoire,e.color,e.generation,e.position)=(?1,?2,?3,?4)
           AND e.line>?5 ORDER BY e.line,e.ply LIMIT 1"
    })?;
    let mut protected = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM opening_line_edge INDEXED BY opening_edge_at
         WHERE (repertoire,color,generation,position,line)=(?1,?2,?3,?4,?5) AND movement<>'')",
    )?;
    let bindings = edge.parameter_count();
    let mut found = Vec::new();
    let mut lower = after.to_owned();
    while found.len() < limit {
        ensure!(!stopped(), crate::optional_read::Unavailable);
        if remaining == 0 {
            return Ok(SupportPage {
                lines: found,
                resume_after: Some(lower),
            });
        }
        remaining -= 1;
        let args = rusqlite::params![repertoire, color, generation, position, lower, movement];
        let Some((id, ply, active)) = edge
            .query_row(&args[..bindings], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get::<_, bool>(2)?))
            })
            .optional()?
        else {
            break;
        };
        lower = id.clone();
        if !active {
            continue;
        }
        let mut hidden = false;
        for blocked in withheld {
            ensure!(!stopped(), crate::optional_read::Unavailable);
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
    Ok(SupportPage {
        lines: found,
        resume_after: None,
    })
}

pub(crate) fn visible_support_after(
    db: &Connection,
    repertoire: &str,
    color: &str,
    position: &str,
    after: &str,
    limit: usize,
    withheld: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<SupportPage> {
    // Bound both distinct supporting identities and disclosure probes.
    // A long blind exercise can protect multiple independent decisions.
    let budget = (8192 / withheld.len().max(1)).clamp(1, 256);
    published(
        db, repertoire, color, position, None, after, limit, withheld, budget, stopped,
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
    // Existing non-filtering consumers can encounter at most 64 unpublished
    // reservations plus one final seek proving that no more support exists.
    let page = published(
        db,
        repertoire,
        color,
        position,
        movement,
        "",
        limit,
        &[],
        limit.saturating_add(65),
        &|| false,
    )?;
    ensure!(
        page.resume_after.is_none(),
        crate::optional_read::Unavailable
    );
    Ok(page.lines)
}
