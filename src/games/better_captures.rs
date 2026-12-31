//! Games reads the immutable review facts committed by tactic qualification.
use super::report_positions::{Address, Report};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

const MAX_LEARNER_TURNS: usize = crate::chess::MAX_PLIES.div_ceil(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    dataset: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Review {
    dataset: String,
    game: String,
    moves: Vec<BetterCapture>,
}

#[derive(Debug, Serialize)]
struct BetterCapture {
    ply: usize,
    movement: String,
}

impl Report for Review {
    fn addresses(&self) -> impl Iterator<Item = Address<'_>> {
        self.moves.iter().map(|row| Address::root(&self.game, row.ply))
    }
}

pub(crate) fn read(snapshot: &Connection, game: String, query: Query) -> Result<Review> {
    let dataset = crate::db::dataset(snapshot)?;
    ensure!(dataset == query.dataset, super::DatasetChanged);
    let moves = snapshot
        .prepare(
            "SELECT ply,movement FROM game_better_captures WHERE game_id=?1 ORDER BY ply LIMIT ?2",
        )?
        .query_map(params![game, MAX_LEARNER_TURNS + 1], |row| {
            Ok(BetterCapture {
                ply: row.get(0)?,
                movement: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        moves.len() <= MAX_LEARNER_TURNS,
        crate::optional_read::Unavailable
    );
    Ok(Review {
        dataset,
        game,
        moves,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn addressed_replay_read_is_independent_of_the_rest_of_the_archive() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("archive.sqlite3");
        let writer = db::Database::init(&path)?;
        let dataset = db::dataset(&writer)?;
        writer.execute_batch(
            "INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
             VALUES ('selected','w','b','white',zeroblob(8),'fixture','*');
             INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             VALUES ('selected',8,1,'position','e1e2','poisoned FEN','poisoned roots');
             INSERT INTO game_better_captures(game_id,ply,movement) VALUES ('selected',8,'e1d1');",
        )?;
        let read_selected = || -> Result<(serde_json::Value, usize)> {
            let mut reader = db::Database::read(&path)?;
            // Load the SQLite schema before measuring the addressed lookup.
            assert_eq!(db::dataset(&reader)?, dataset);
            let steps = Arc::new(AtomicUsize::new(0));
            let counter = steps.clone();
            reader.progress_handler(
                1,
                Some(move || counter.fetch_add(1, Ordering::Relaxed) >= 200),
            );
            let view = read(
                &mut reader,
                "selected".into(),
                Query {
                    dataset: dataset.clone(),
                },
            )?;
            assert_eq!(reader.total_changes(), 0);
            Ok((serde_json::to_value(view)?, steps.load(Ordering::Relaxed)))
        };
        let before = read_selected()?;
        writer.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
             INSERT INTO games(id,white,black,learner_color,game_ir,occurrence,outcome)
             SELECT printf('other-%05d',i),'w','b','white',zeroblob(8),'fixture','*' FROM n;
             INSERT INTO fork_findings(game_id,ply,detector_version,position_id,played_move,fen,roots)
             SELECT id,8,1,'position','e1e2','poisoned FEN','poisoned roots' FROM games WHERE id!='selected';
             INSERT INTO game_better_captures(game_id,ply,movement)
             SELECT id,8,'e1f1' FROM games WHERE id!='selected';",
        )?;
        let after = read_selected()?;
        eprintln!(
            "Addressed replay SQL steps before/after archive growth: {}/{}",
            before.1, after.1
        );
        assert_eq!(before, after);
        assert_eq!(
            after.0["moves"],
            serde_json::json!([{ "ply": 8, "movement": "e1d1" }])
        );
        Ok(())
    }
}
