//! Disposable projections of the companion's persistent, engine-versioned PV cache.
//! Key by the entire position after the solution move. Never read Study or Queue.
use crate::{chess, opening_engine, optional_read};
use pgn_reader::shakmaty::Position;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{LazyLock, Mutex},
    time::Duration,
};
use tokio::sync::watch;

type Lines = Vec<Vec<String>>;
static LINES: LazyLock<Mutex<HashMap<String, Lines>>> = LazyLock::new(Default::default);

pub(crate) fn lookup(fen: &str) -> Option<Lines> {
    LINES.try_lock().ok()?.get(fen).cloned()
}

fn positions(route: chess::Route) -> anyhow::Result<Vec<String>> {
    let mut board = chess::strict_position(&route.fen)?;
    let mut positions = vec![];
    for (i, movement) in route.moves.iter().take(12).enumerate() {
        board.play_unchecked(chess::parse_move(&board, movement)?);
        if i % 2 == 0 && !board.is_game_over() {
            positions.push(chess::fen(&board));
        }
    }
    Ok(positions)
}

pub(crate) async fn backfill(database: PathBuf, mut stop: watch::Receiver<bool>) {
    let mut cursor = String::new();
    let mut pending = Vec::new();
    let mut full_line = false;
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
        if pending.is_empty() {
            let after = cursor.clone();
            let page = optional_read::read_value(
                optional_read::Reader::LessonBackfill,
                database.clone(),
                move |db, _| crate::catalog::lesson_routes(db, &after, full_line),
            )
            .await;
            let Ok(rows) = page else { continue };
            if rows.is_empty() {
                cursor.clear();
                full_line = !full_line;
                if full_line {
                    continue;
                }
                tokio::select! {
                    _ = stop.changed() => return,
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                }
            }
            for (id, route) in rows {
                cursor = id;
                if let Some(targets) = route.and_then(|r| positions(r).ok()) {
                    pending.extend(targets);
                }
            }
        }
        let Some(fen) = core::iter::from_fn(|| pending.pop()).find(|fen| lookup(fen).is_none())
        else {
            continue;
        };

        let result = tokio::select! {
            _ = stop.changed() => return,
            result = opening_engine::lesson_lines(&database, fen.clone()) => result,
        };
        if let Some(lines) = result
            && (1..=2).contains(&lines.len())
            && lines
                .iter()
                .all(|l| (1..=15).contains(&l.len()) && l.iter().all(|m| m.len() <= 5))
            && let Ok(mut cache) = LINES.try_lock()
        {
            if cache.len() >= 8192
                && let Some(key) = cache.keys().next().cloned()
            {
                cache.remove(&key);
            }
            cache.insert(fen, lines);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_routes_exclude_retired_and_replaced_content() -> anyhow::Result<()> {
        let db = rusqlite::Connection::open_in_memory()?;
        db.execute_batch(r#"
          CREATE TABLE tactics(id TEXT PRIMARY KEY, retired INTEGER, route TEXT);
          CREATE TABLE lichess_members(puzzle TEXT,version TEXT);
          CREATE INDEX lichess_members_puzzle ON lichess_members(puzzle,version);
          INSERT INTO lichess_members VALUES ('pack','v');
          CREATE TABLE lichess_cards(puzzle TEXT PRIMARY KEY,version TEXT,card TEXT UNIQUE);
          CREATE TABLE lichess_versions(puzzle TEXT,version TEXT,fen TEXT,moves TEXT,PRIMARY KEY(puzzle,version));
          INSERT INTO tactics VALUES ('a',1,'{"fen":"old","moves":[]}'),('b',0,'{"fen":"obsolete","moves":[]}');
          INSERT INTO lichess_cards VALUES ('p','new','b'),('retired','v','a');
          INSERT INTO lichess_versions VALUES ('p','old','obsolete','[]'),('retired','v','obsolete','[]'),('pack','v','pack-start','[]'),
          ('p','new','4kb1r/ppp2ppp/8/3r3b/3n4/3N3P/PPP1BPP1/R1BKR3 b - - 0 1','["h5e2","e1e2","d4e2"]');
          PRAGMA query_only=ON;"#)?;
        let page = crate::catalog::lesson_routes(&db, "", false)?;
        assert_eq!(page.len(), 2);
        assert!(page.iter().all(|(_, route)| route.is_none()));
        let mut current = crate::catalog::lesson_routes(&db, "", true)?;
        assert_eq!(current.len(), 4);
        assert!(current[0].1.is_none() && current[1].1.is_none());
        assert_eq!(current[2].1.as_ref().unwrap().fen,"pack-start");
        let cursor = current.last().unwrap().0.clone();
        let targets = positions(current.pop().unwrap().1.unwrap())?;
        assert_eq!(targets.len(), 2);
        assert_eq!(
            targets[0],
            "4kb1r/ppp2ppp/8/3r4/3n4/3N3P/PPP1bPP1/R1BKR3 w - - 0 2"
        );
        assert!(crate::catalog::lesson_routes(&db, &cursor, true)?.is_empty());
        Ok(())
    }
}
