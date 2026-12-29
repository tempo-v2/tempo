//! The same first-opportunity totals as Tactical Trends, independent of impact analysis.
use super::{Days, Local, Result, basis};
use rusqlite::Connection;

pub(crate) fn recent_misses(db: &Connection, dataset: &str) -> Result<Vec<(String, u32)>> {
    basis(db, dataset)?;
    let today = Local::now().date_naive();
    let mut query = db.prepare(
        "SELECT motif,sum(missed) FROM trend_daily
         WHERE day BETWEEN ?1 AND ?2 GROUP BY motif HAVING sum(missed)>0 ORDER BY motif",
    )?;
    Ok(query
        .query_map(
            [(today - Days::new(29)).to_string(), today.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?)
}
