//! Maia owns the model profile and the read-only serving contract for published predictions.
use crate::chess;
use pgn_reader::shakmaty::Chess;
use rusqlite::{Connection, OpenFlags};
use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant},
};
// This adapter consumes the saved distribution format published by tools/maia_model.py.
// The profile includes the weights digest, rating, history length and cache format.
pub(crate) const CONTRACT: &str = include_str!("../tools/saved_maia_policy.json");
pub(crate) const WORKER: &str = include_str!("../tools/maia_model.py");

#[derive(serde::Deserialize)]
struct Contract {
    cache: String,
    lookup: String,
    history: usize,
}

fn contract() -> &'static Contract {
    static PROFILE: OnceLock<Contract> = OnceLock::new();
    PROFILE.get_or_init(|| serde_json::from_str(CONTRACT).expect("embedded Maia policy contract"))
}

/// History keys retain only the eight most recent model positions, oldest first.
#[derive(Default)]
pub(crate) struct History(VecDeque<String>);

impl History {
    pub fn push(&mut self, board: &Chess) {
        if self.0.len() == contract().history {
            self.0.pop_front();
        }
        let fen = chess::fen(board);
        self.0
            .push_back(fen.rsplitn(3, ' ').last().unwrap_or(&fen).to_owned());
    }
    pub fn distribution(&mut self, board: &Chess) -> Option<BTreeMap<String, f64>> {
        distribution(&self.0.make_contiguous().join("|"), board)
    }
}
fn saved_distribution(path: &Path, history: &str, board: &Chess) -> Option<BTreeMap<String, f64>> {
    let cache = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    cache.busy_timeout(Duration::ZERO).ok()?;
    let deadline = Instant::now() + Duration::from_millis(10);
    cache.progress_handler(32, Some(move || Instant::now() >= deadline));
    let json: String = cache
        .query_row(&contract().lookup, [history], |r| r.get(0))
        .ok()?;
    let moves: BTreeMap<String, f64> = serde_json::from_str(&json).ok()?;
    let legal = chess::legal(board);
    (moves.len() == legal.len()
        && legal
            .iter()
            .all(|uci| moves.get(uci).is_some_and(|p| (0.0..=1.0).contains(p)))
        && (moves.values().sum::<f64>() - 1.).abs() <= 1e-8)
        .then_some(moves)
}

fn distribution(history: &str, board: &Chess) -> Option<BTreeMap<String, f64>> {
    let home = std::env::var_os("HOME")?;
    saved_distribution(
        &Path::new(&home)
            .join("Library/Application Support/Tempo Lean/Maia3")
            .join(&contract().cache),
        history,
        board,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_complete_published_history_and_rejects_partial_or_locked() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("policy.sqlite3");
        let mut board = chess::position("")?;
        let mut history = History::default();
        history.push(&board);
        use pgn_reader::shakmaty::Position;
        let movement = chess::parse_move(&board, "e2e4")?;
        board.play_unchecked(movement);
        history.push(&board);
        let history = history.0.make_contiguous().join("|");
        let db = Connection::open(&path)?;
        let spec: serde_json::Value = serde_json::from_str(CONTRACT)?;
        db.execute_batch(spec["schema"].as_str().unwrap())?;
        let mut moves: BTreeMap<String, f64> =
            chess::legal(&board).into_iter().map(|m| (m, 0.)).collect();
        *moves.get_mut("e7e5").unwrap() = 1.;
        let save = |moves: &BTreeMap<String, f64>| -> anyhow::Result<()> {
            db.execute(
                spec["publish"].as_str().unwrap(),
                (&history, serde_json::to_string(moves)?),
            )?;
            Ok(())
        };
        save(&moves)?;
        assert_eq!(
            saved_distribution(&path, &history, &board),
            Some(moves.clone())
        );
        assert!(saved_distribution(&path, "other route", &board).is_none());
        db.execute_batch("BEGIN EXCLUSIVE")?;
        assert!(saved_distribution(&path, &history, &board).is_none());
        db.execute_batch("ROLLBACK")?;
        moves.remove("c7c5");
        save(&moves)?;
        assert!(saved_distribution(&path, &history, &board).is_none());
        Ok(())
    }
}
