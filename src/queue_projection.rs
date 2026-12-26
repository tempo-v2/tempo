//! Queue seeding fence shared by order construction, selection and ranking.
use anyhow::Result;
use rusqlite::Connection;

pub(crate) fn prepared(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT ready FROM prepared_queue_state WHERE singleton=1",
        [],
        |row| row.get(0),
    )?)
}
