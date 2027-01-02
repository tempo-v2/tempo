//! Addressed Learning facts for opening practice and assessment.
use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use std::collections::HashSet;

pub(crate) fn introduced(db: &Connection, cards: &[&str]) -> Result<HashSet<String>> {
    let mut stmt = db.prepare_cached(
        "SELECT l.card_id FROM json_each(?1) addressed
         CROSS JOIN learning l ON l.card_id=addressed.value",
    )?;
    let mut introduced = HashSet::new();
    for chunk in cards.chunks(512) {
        for card in stmt.query_map([serde_json::to_string(chunk)?], |row| row.get::<_, String>(0))? {
            introduced.insert(card?);
        }
    }
    Ok(introduced)
}

pub(crate) fn is_introduced(db: &Connection, card: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM learning WHERE card_id=?1)")?
        .query_row([card], |row| row.get(0))?)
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

/// The lifetime of a repertoire's introduced moves, independent of grades.
pub(crate) fn reset_revision(db: &Connection, repertoire: &str) -> Result<i64> {
    Ok(db.prepare_cached(
        "SELECT coalesce((SELECT revision FROM opening_introduction_resets WHERE repertoire=?1),0)",
    )?.query_row([repertoire], |row| row.get(0))?)
}

/// New opening introductions have distinct, increasing sequence numbers.
/// Routine grades update learning in place. The scoped reset revision
/// separately fences deletions below this high water.
pub(crate) fn introduction_frontier(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(sequence),0) FROM opening_introduction_order",
        [],
        |row| row.get(0),
    )?)
}
