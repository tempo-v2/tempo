//! Compose addressed Games and Maia facts for the opponent's current fork.
pub(crate) use crate::games::miss_counts::upgrade;
use crate::{
    catalog, chess, coverage::saved, games::miss_counts as game_misses, scanner::AuthoredReply,
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;

pub struct Signal {
    pub misses: u64,
    pub maia: Option<f64>,
}

pub fn branches(
    db: &Connection,
    repertoire: &str,
    root_fen: &str,
    prefix: &[String],
    options: &[String],
) -> Result<Vec<Signal>> {
    let mut board = chess::position(root_fen)?;
    let root = chess::fen(&board);
    let mut history = saved::History::default();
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
    options
        .iter()
        .map(|uci| {
            let mut child = board.clone();
            child.play_unchecked(chess::parse_move(&board, uci)?);
            let reply = catalog::comparison_reply_at(
                db,
                &chess::position_id(&child),
                repertoire,
                chess::color_name(child.turn()),
            )?;
            let misses = match reply {
                AuthoredReply::Expected { version, .. } => {
                    game_misses::count(db, repertoire, &hash, uci, &version)?
                }
                _ => 0,
            };
            Ok(Signal {
                misses,
                maia: prediction.as_ref().and_then(|m| m.get(uci).copied()),
            })
        })
        .collect()
}
