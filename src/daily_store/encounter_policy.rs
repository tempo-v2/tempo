//! Read-only batch over the caller's archive snapshot. Only positions at
//! which the learner actually made a move are encounters.
use crate::{chess, games::DatedMainlines};
use anyhow::{Context, Result, ensure};
use chrono::{Days, NaiveDate};
use pgn_reader::shakmaty::Position;
use rusqlite::Connection;
use std::collections::{BTreeMap, HashSet};

const MAX_BYTES: usize = 32 * 1024 * 1024;
const DAYS: u64 = 450;
const PLIES: usize = 30;

pub(crate) fn encounter_scores(
    db: &Connection,
    day: NaiveDate,
    positions: &HashSet<String>,
    budget: &mut crate::games::MainlineBudget,
    stopped: &dyn Fn() -> bool,
) -> Result<BTreeMap<String, f64>> {
    if positions.is_empty() {
        return Ok(BTreeMap::new());
    }
    let first = day
        .checked_sub_days(Days::new(DAYS))
        .context("invalid encounter date")?;
    let mut cursor = DatedMainlines::new(db, first, day)?;
    let start = chess::fen(&chess::position("")?);
    let mut counts = BTreeMap::<(&str, u64), u32>::new();
    while let Some(page) = cursor.next_page(db, budget, stopped)? {
        for (date, learner, line) in page {
            let age = (day - date).num_days();
            if line.start() != start {
                continue;
            }
            let mut board = chess::position("")?;
            let mut seen = HashSet::new();
            for movement in line.moves().take(PLIES) {
                ensure!(!stopped(), "encounter replay stopped");
                let played = chess::parse_move(&board, &movement)?;
                if board.turn() == learner
                    && let Some(key) = positions.get(&chess::position_id(&board))
                    && seen.insert(key.as_str())
                {
                    *counts.entry((key, age as u64)).or_default() += 1;
                }
                board.play_unchecked(played);
            }
        }
    }
    // Sum by increasing age independently of import or transposition order.
    let mut scores = BTreeMap::new();
    let mut output = 0;
    for ((key, age), count) in counts {
        ensure!(!stopped(), "encounter scoring stopped");
        if !scores.contains_key(key) {
            output += key.len() + size_of::<f64>();
            ensure!(output <= MAX_BYTES, "encounter scores too large");
        }
        // Split whole half-lives so one newer visit and two visits exactly
        // fourteen days older have identical binary scores.
        let weight = (-((age % 14) as f64) / 14.0).exp2() * 2.0_f64.powi(-((age / 14) as i32));
        *scores.entry(key.to_owned()).or_default() += f64::from(count) * weight;
    }
    Ok(scores)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_ir::Mainline;

    fn archive() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE games(ordinal INTEGER PRIMARY KEY,id TEXT UNIQUE,learner_color TEXT,
               played_on TEXT,occurrence TEXT,game_ir BLOB);",
        )?;
        db.execute_batch(include_str!("../coverage_archive_index.sql"))?;
        Ok(db)
    }

    fn add(db: &Connection, date: &str, side: &str, moves: &str) -> Result<()> {
        let ir = Mainline::validate(&chess::Route {
            fen: String::new(),
            moves: moves.split_ascii_whitespace().map(str::to_owned).collect(),
        })?
        .encode();
        db.execute(
            "INSERT INTO games(id,learner_color,played_on,occurrence,game_ir)
             VALUES (hex(randomblob(8)),?1,?2,'[null,null,null]',?3)",
            (side, date, ir),
        )?;
        Ok(())
    }

    fn position(moves: &str) -> Result<String> {
        let mut board = chess::position("")?;
        for movement in moves.split_ascii_whitespace() {
            let played = chess::parse_move(&board, movement)?;
            board.play_unchecked(played);
        }
        Ok(chess::position_id(&board))
    }

    #[test]
    fn counts_learner_turn_once_per_game_across_repetitions_and_move_orders() -> Result<()> {
        let db = archive()?;
        let start = position("")?;
        let after_e4 = position("e2e4")?;
        let transposition = position("g1f3 g8f6 b1c3 b8c6")?;
        let keys = HashSet::from([start.clone(), after_e4.clone(), transposition.clone()]);
        add(
            &db,
            "2026-12-14",
            "white",
            "g1f3 g8f6 f3g1 f6g8 g1f3 g8f6 b1c3 b8c6 e2e4",
        )?;
        add(&db, "2026-12-14", "white", "b1c3 b8c6 g1f3 g8f6 d2d4")?;
        add(&db, "2026-12-14", "black", "e2e4")?;
        add(&db, "2026-12-14", "white", "e2e4 e7e5")?;
        add(&db, "2026-12-14", "black", "e2e4 e7e5")?;
        add(&db, "2026-11-30", "black", "e2e4 c7c6")?;
        let day = "2026-12-28".parse()?;
        let writes = db.total_changes();
        let scores = encounter_scores(&db, day, &keys, &mut Default::default(), &|| false)?;
        let mut limited = crate::games::MainlineBudget::default();
        limited.remaining = 1;
        assert!(encounter_scores(&db, day, &keys, &mut limited, &|| false).is_err());
        assert_eq!(scores[&start], 1.5);
        assert_eq!(scores[&after_e4], 0.75);
        assert_eq!(scores[&transposition], 1.0);
        assert_eq!(db.total_changes(), writes);
        assert!(encounter_scores(&db, day, &keys, &mut Default::default(), &|| true).is_err());
        Ok(())
    }

    #[test]
    fn stops_after_ply_thirty_and_keeps_legal_position_rights() -> Result<()> {
        let db = archive()?;
        let prefix = "g1f3 g8f6 f3g1 f6g8 ".repeat(7);
        let path = format!("{prefix}e2e4 c7c6 d2d4 d7d5");
        add(&db, "2026-12-14", "black", &path)?;
        let at_thirty = position("e2e4")?;
        let later = position("e2e4 c7c6 d2d4")?;
        let rights = position("e2e4 a7a6 e4e5 d7d5")?;
        let expired = position("e2e4 a7a6 e4e5 d7d5 g1f3 g8f6 f3g1 f6g8")?;
        assert_ne!(rights, expired);
        add(&db, "2026-12-14", "white", "e2e4 a7a6 e4e5 d7d5 e5d6")?;
        let castle = position("h2h3 h7h6")?;
        let lost = position("h2h3 h7h6 h1h2 h8h7 h2h1 h7h8")?;
        assert_ne!(castle, lost);
        add(&db, "2026-12-14", "white", "h2h3 h7h6 a2a3")?;
        let keys = HashSet::from([
            at_thirty.clone(),
            later,
            rights.clone(),
            expired,
            castle.clone(),
            lost,
        ]);
        let scores = encounter_scores(
            &db,
            "2026-12-28".parse()?,
            &keys,
            &mut Default::default(),
            &|| false,
        )?;
        assert_eq!(
            scores,
            BTreeMap::from([(at_thirty, 0.5), (rights, 0.5), (castle, 0.5)])
        );
        Ok(())
    }

    #[test]
    fn seek_pages_keep_completed_days_and_skip_unrelated_invalid_payloads() -> Result<()> {
        let db = archive()?;
        let start = position("")?;
        let keys = HashSet::from([start.clone()]);
        let day: NaiveDate = "2026-12-28".parse()?;
        for _ in 0..33 {
            add(&db, "2026-12-14", "white", "d2d4")?;
        }
        for age in [450, 451, 0] {
            add(&db, &(day - Days::new(age)).to_string(), "white", "d2d4")?;
        }
        db.execute_batch("UPDATE games SET game_ir=X'FF' WHERE ordinal IN (35,36)")?;
        let scores = encounter_scores(&db, day, &keys, &mut Default::default(), &|| false)?;
        assert_eq!(scores[&start], 16.5 + (-450.0_f64 / 14.).exp2());
        db.execute_batch("UPDATE games SET game_ir=X'FF' WHERE ordinal=33")?;
        assert!(encounter_scores(&db, day, &keys, &mut Default::default(), &|| false).is_err());
        Ok(())
    }
}
