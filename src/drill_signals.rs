//! Compose addressed Games and Maia facts for the opponent's current fork.
use crate::{chess, drill_routes::Move, games::miss_counts as game_misses, maia_model};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;

pub struct Signal {
    pub misses: Option<u64>,
    pub maia: Option<f64>,
}

pub fn branches(
    db: &Connection,
    repertoire: &str,
    root_fen: &str,
    prefix: &[String],
    options: &[Move],
) -> Result<Vec<Signal>> {
    let mut board = chess::position(root_fen)?;
    let root = chess::fen(&board);
    let mut history = maia_model::History::default();
    history.push(&board);
    ensure!(
        prefix.len() <= chess::MAX_PLIES,
        "Drill route exceeds ply limit"
    );
    for step in prefix {
        let movement = chess::parse_move(&board, step)?;
        board.play_unchecked(movement);
        history.push(&board);
    }
    let prediction = history.distribution(&board);
    let hash = game_misses::prefix_key(&root, prefix);
    let misses = options
        .iter()
        .map(|movement| {
            game_misses::count(
                db,
                repertoire,
                &hash,
                &movement.uci,
                &movement.answer_version,
            )
        })
        .collect::<Result<Vec<_>>>()
        .ok();
    Ok(options
        .iter()
        .enumerate()
        .map(|(i, movement)| Signal {
            misses: misses.as_ref().map(|counts| counts[i]),
            maia: prediction
                .as_ref()
                .and_then(|m| m.get(&movement.uci).copied()),
        })
        .collect())
}
