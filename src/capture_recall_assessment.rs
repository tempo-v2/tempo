//! Learning's addressed assessment of an issued captured recall.
use anyhow::{ensure, Result};
use rand::Rng;
use rusqlite::Connection;
use crate::{capture_recall, learning::Rating, recall_availability::QueueAvailability};

pub(crate) enum Assessment {
    Stale,
    Deferred(QueueAvailability),
    Confirmed { generation: i64 },
}

/// Assess the exact issued identity. `completion_basis` is the authoritative
/// count supplied by application composition, not a Queue selection fact.
pub(crate) fn assess(
    db: &Connection, attempt: i64, card: &str, version: &str,
    rating: Rating, completion_basis: i64,
) -> Result<Assessment> {
    let Some((generation, issued_card, issued_version)) = capture_recall::issued(db, attempt)? else {
        return Ok(Assessment::Stale);
    };
    let Some(current) = capture_recall::get(db, card)?.filter(|o|
        o.generation == generation && o.card == issued_card && o.card == card
            && o.version == issued_version && o.version == version
    ) else { return Ok(Assessment::Stale) };
    match (current.phase, rating) {
        (capture_recall::Phase::Introduction, _) | (capture_recall::Phase::Confirmation, Rating::Again) => {
            let required = rand::rng().random_range(3..=15);
            let next = match current.phase {
                capture_recall::Phase::Introduction => capture_recall::begin_confirmation(db, &current, completion_basis, required)?,
                capture_recall::Phase::Confirmation => capture_recall::restart(db, &current, completion_basis, required)?,
            };
            let next = next.ok_or_else(|| anyhow::anyhow!("Recall assessment changed"))?;
            Ok(Assessment::Deferred(capture_recall::queue_availability(&next)))
        }
        (capture_recall::Phase::Confirmation, Rating::Good) => {
            ensure!(capture_recall::complete(db, &current)?, "Recall assessment changed");
            Ok(Assessment::Confirmed { generation })
        }
    }
}
