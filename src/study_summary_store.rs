use crate::study_summary::SummaryBucket;
use rusqlite::Connection;

/// The only consumer of this read is the Study view. Losing the decoration
/// must leave Current and the accepting opening transaction available.
pub(crate) fn read(db: &Connection, attempt: i64) -> Option<SummaryBucket> {
    db.query_row(
        "SELECT summary_bucket FROM attempts WHERE id=?1",
        [attempt],
        |row| {
            Ok(row
                .get_ref(0)?
                .as_str()
                .ok()
                .and_then(SummaryBucket::from_key))
        },
    )
    .ok()
    .flatten()
}
