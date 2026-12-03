//! Store mutations for the user's versioned review list.
use anyhow::Result;
use rusqlite::Connection;

pub(crate) fn mark(db: &Connection, card: &str, version: &str) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO study_card_marks(card,version) VALUES(?1,?2)",
        (card, version),
    )?;
    Ok(())
}

pub(crate) fn unmark(db: &Connection, card: &str, version: &str) -> Result<bool> {
    Ok(db.execute(
        "DELETE FROM study_card_marks WHERE card=?1 AND version=?2",
        (card, version),
    )? == 1)
}

pub(crate) fn replace(db: &Connection, old: (&str, &str), new: Option<(&str, &str)>) -> Result<()> {
    if unmark(db, old.0, old.1)?
        && let Some((card, version)) = new
    {
        mark(db, card, version)?;
    }
    Ok(())
}
