//! Indexed membership of published standard-start moves. The empty movement
//! records a reached terminal board and can never be offered as a move.
use crate::{chess, db};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;
use std::time::{Duration, Instant};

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

// The stopped upgrade is atomic. Stream at most one bounded route at a
// time, including staged generations which can be published after restart.
pub(crate) fn upgrade(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure!(
        db::Database::version(&tx)? == db::TACTIC_STORAGE_SCHEMA,
        "Expected schema 114"
    );
    tx.execute_batch(INSTALL)?;
    let deadline = Instant::now() + Duration::from_secs(900);
    {
        let mut scan=tx.prepare("SELECT repertoire,color,line,drill_path FROM opening_catalog_line WHERE drill_root=?1 AND drill_path IS NOT NULL")?;
        let fen = chess::fen(&chess::position("")?);
        let mut rows = scan.query([&fen])?;
        while let Some(row) = rows.next()? {
            let path = row.get_ref(3)?.as_str()?;
            ensure!(
                path.len() <= crate::catalog::MAX_PUBLISHED_ROUTE_BYTES,
                "Invalid indexed path"
            );
            let edges = prepare(
                &chess::Route {
                    fen: fen.clone(),
                    moves: serde_json::from_str(path)?,
                },
                &|| Instant::now() >= deadline,
            )?;
            write(
                &tx,
                row.get_ref(0)?.as_str()?,
                row.get_ref(1)?.as_str()?,
                row.get_ref(2)?.as_str()?,
                &edges,
                0,
            )?;
        }
    }
    tx.pragma_update(None, "user_version", db::OPENING_EDGE_SCHEMA)?;
    tx.commit()?;
    Ok(())
}

const LOOKUP:&str="SELECT e.line,min(e.ply) FROM opening_catalog_head h
 CROSS JOIN opening_line_edge e INDEXED BY opening_edge_at
 ON (e.repertoire,e.color)=(h.repertoire,h.color)
 CROSS JOIN opening_catalog_line m ON (m.repertoire,m.color,m.generation,m.line)=(h.repertoire,h.color,h.generation,e.line)
 WHERE (h.repertoire,h.color,e.position)=(?1,?2,?3) AND m.drill_path IS NOT NULL AND e.line>?4
 GROUP BY e.line ORDER BY e.line LIMIT ?5";
const EDGE:&str="SELECT e.line,min(e.ply) FROM opening_catalog_head h
 CROSS JOIN opening_line_edge e INDEXED BY opening_edge_move
 ON (e.repertoire,e.color)=(h.repertoire,h.color)
 CROSS JOIN opening_catalog_line m ON (m.repertoire,m.color,m.generation,m.line)=(h.repertoire,h.color,h.generation,e.line)
 WHERE (h.repertoire,h.color,e.position,e.movement)=(?1,?2,?3,?4) AND m.drill_path IS NOT NULL
 GROUP BY e.line ORDER BY e.line LIMIT ?5";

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, db::Database};
    #[test]
    fn upgrade_indexes_existing_publications() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("old");
        let conn = Database::predecessor(&path, db::TACTIC_STORAGE_SCHEMA)?;
        let line = catalog::save_opening(
            &conn,
            &catalog::OpeningInput {
                name: "Historical".into(),
                color: "white".into(),
                route: chess::Route {
                    fen: String::new(),
                    moves: vec!["e2e4".into()],
                },
                start_at: 0,
            },
            None,
        )?;
        drop(conn);
        Database::migrate_empty_or_current(&path)?;
        Database::migrate_empty_or_current(&path)?;
        let conn = Database::init(&path)?;
        let start = chess::position_id(&chess::position("")?);
        assert_eq!(
            support(&conn, &line, "white", &start, Some("e2e4"), 1)?,
            vec![(line.clone(), 0)]
        );
        assert_eq!(count(&conn, &line)?, 2);
        Ok(())
    }
}
