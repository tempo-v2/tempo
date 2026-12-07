//! Addressed Learning facts for external opening assessment.
use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;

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
