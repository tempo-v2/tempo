//! Resolve only the moves disclosed by a tactical report. An earlier move
//! in the archived game provides board context, not a recommendation.
use crate::{chess, optional_read::Unavailable};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;

pub(crate) struct Address<'a> {
    pub(super) game: &'a str,
    pub(super) ply: usize,
    // A suggestion line starts at the addressed ply, including its root move.
    pub(super) continuation: &'a [String],
}

impl<'a> Address<'a> {
    pub(super) fn root(game: &'a str, ply: usize) -> Self {
        Self {
            game,
            ply,
            continuation: &[],
        }
    }
}

pub(crate) trait Report {
    fn addresses(&self) -> impl Iterator<Item = Address<'_>>;
}

pub(crate) fn intersects<'a>(
    db: &Connection,
    addresses: impl Iterator<Item = Address<'a>>,
    positions: &[String],
    check: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    if positions.is_empty() {
        return Ok(false);
    }
    // At most 25 rows, or 512 captures from one game. Read and replay
    // each addressed canonical mainline once, up to its last reported ply.
    let mut rows: Vec<_> = addresses.collect();
    rows.sort_unstable_by_key(|row| (row.game, row.ply));
    for group in rows.chunk_by(|a, b| a.game == b.game) {
        check()?;
        let game = super::archived_mainline(db, group[0].game)?.ok_or(Unavailable)?;
        let mut board = chess::position(game.start()).map_err(|_| Unavailable)?;
        let mut played = game.moves().enumerate().peekable();
        for row in group {
            check()?;
            ensure!(game.has_move(row.ply), Unavailable);
            while let Some((_, movement)) = played.next_if(|(ply, _)| *ply < row.ply) {
                check()?;
                let legal = chess::parse_move(&board, &movement).map_err(|_| Unavailable)?;
                board.play_unchecked(legal);
            }
            if positions.contains(&chess::position_id(&board)) {
                return Ok(true);
            }
            // The root was checked above. Advance along the suggestion
            // only as far as the position before its final emitted move.
            let line = row.continuation;
            ensure!(line.len() <= chess::exchanges::MAX_PLIES, Unavailable);
            if let Some((_, prefix)) = line.split_last() {
                let mut branch = board.clone();
                for movement in prefix {
                    check()?;
                    let legal = chess::parse_move(&branch, movement).map_err(|_| Unavailable)?;
                    branch.play_unchecked(legal);
                    if positions.contains(&chess::position_id(&branch)) {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}
