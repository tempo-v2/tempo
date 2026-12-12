//! Addressed Learning facts for opening practice and assessment.
use anyhow::{Result, ensure};
use rusqlite::Connection;
use serde::Serialize;
use std::collections::HashSet;

pub(crate) fn introduced(db: &Connection, cards: &[&str]) -> Result<HashSet<String>> {
    ensure!(cards.len() <= crate::chess::MAX_PLIES / 2 + 1, "Opening introduction address limit");
    let mut stmt = db.prepare_cached(
        "SELECT l.card_id FROM json_each(?1) addressed
         CROSS JOIN learning l ON l.card_id=addressed.value",
    )?;
    let rows = stmt.query_map([serde_json::to_string(cards)?], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn basis(db: &Connection, card: &str) -> Result<(bool, i64)> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM learning WHERE card_id=?1),
                coalesce((SELECT revision FROM opening_learning_revision WHERE card=?1),0)",
        [card],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

#[derive(Serialize)]
pub(crate) struct Memory {
    stability: f64,
    difficulty: f64,
    last_at: i64,
    due_at: i64,
    schedule_version: i64,
}

pub(crate) fn memory(db: &Connection, card: &str) -> Result<Memory> {
    Ok(db.query_row(
        "SELECT l.stability,l.difficulty,l.last_at,l.due_at,coalesce(r.revision,0)
         FROM learning l LEFT JOIN opening_learning_revision r ON r.card=l.card_id
         WHERE l.card_id=?1",
        [card],
        |row| {
            Ok(Memory {
                stability: row.get(0)?,
                difficulty: row.get(1)?,
                last_at: row.get(2)?,
                due_at: row.get(3)?,
                schedule_version: row.get(4)?,
            })
        },
    )?)
}
