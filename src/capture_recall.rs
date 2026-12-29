//! Learning's confirmation gate for personal captures. Queue owns offers.
use crate::learning::Rating;
use anyhow::Result;
use rusqlite::Connection;

pub(crate) fn needs_confirmation(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_grant_eligible WHERE card_id=?1)",
        [card], |row| row.get(0),
    )?)
}

/// Only a newly issued attempt can grade this outstanding Learning obligation.
/// A changed recall marker revokes that grant, even for identical content.
pub(crate) fn grant(db: &Connection, card: &str, attempt: i64) -> Result<()> {
    if !needs_confirmation(db, card)? {
        return Ok(());
    }
    db.execute(
        "INSERT INTO capture_grant(card_id,attempt) VALUES(?1,?2)
         ON CONFLICT(card_id) DO UPDATE SET attempt=excluded.attempt",
        (card, attempt),
    )?;
    Ok(())
}

pub(crate) fn granted(db: &Connection, card: &str, attempt: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_grant WHERE card_id=?1 AND attempt=?2)",
        (card, attempt), |row| row.get(0),
    )?)
}

pub(crate) fn admit_reviewed(db: &Connection, card: &str) -> Result<()> {
    db.execute("INSERT OR IGNORE INTO capture_recall(card_id) VALUES(?1)", [card])?;
    Ok(())
}

pub(crate) fn waiting(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_recall_waiting WHERE card_id=?1)",
        [card], |row| row.get(0),
    )?)
}

pub(crate) fn defer_rating(db: &Connection, card: &str, rating: Rating, basis: i64, ready: bool) -> Result<bool> {
    if matches!(rating, Rating::Good) && ready
        && db.execute("DELETE FROM capture_recall WHERE card_id=?1", [card])? != 0
    {
        return Ok(false);
    }
    restart(db, card, basis)?;
    Ok(true)
}

pub(crate) fn restart(db: &Connection, card: &str, basis: i64) -> Result<()> {
    db.execute(
        "INSERT INTO capture_recall VALUES(?1,?2)
         ON CONFLICT(card_id) DO UPDATE SET after_completion=excluded.after_completion",
        (card, basis),
    )?;
    Ok(())
}

pub(crate) fn has_waiting(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capture_recall WHERE after_completion>=0)",
        [], |row| row.get(0),
    )?)
}

// The clock retains at most sixteen distinct card completions. Either of
// these cutoffs advancing can make a waiting confirmation available.
pub(crate) fn readiness_changed(
    db: &Connection, before: &[(String,i64)], after: &[(String,i64)],
) -> Result<bool> {
    for index in [2, 3] {
        let previous = before.get(index).map_or(0, |entry| entry.1);
        let current = after.get(index).map_or(0, |entry| entry.1);
        if current > previous && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM capture_recall WHERE after_completion>=?1 AND after_completion<?2)",
            (previous, current), |row| row.get::<_,bool>(0),
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The exact Store projection capability used by consumer SQL guards.
/// Direct reads/writes have no matching accessor, and remain denied.
#[cfg(test)]
pub(crate) fn candidate_projection_access(context: rusqlite::hooks::AuthContext<'_>) -> Option<bool> {
    use rusqlite::hooks::AuthAction::{Delete, Insert, Read, Select};
    let accessor = context.accessor?;
    let allowed = match accessor {
        "capture_recall_outstanding" => matches!(context.action,
            Select | Read { table_name: "capture_recall", column_name: "card_id" }),
        "capture_recall_unhold" => matches!(context.action,
            Select
                | Read { table_name: "prepared_queue", column_name: "card_id" | "kind" | "availability_version" | "active" | "tactic_source" | "tactic_hold_until" }
                | Read { table_name: "capture_recall_outstanding", column_name: "card_id" }
                | Read { table_name: "queue_issued", column_name: "card_id" }
                // SQLite prepares the parent-key check for the addressed reservation.
                | Read { table_name: "cards", column_name: "id" }
                | Insert { table_name: "queue_pending" }),
        "capture_recall_start" => matches!(context.action,
            Select | Read { table_name: "capture_recall", column_name: "card_id" | "after_completion" }),
        "capture_recall_ready_before" => matches!(context.action,
            Select | Read { table_name: "study_recent_completion", column_name: "completed" }),
        "capture_recall_candidate_input" => matches!(context.action,
            Select
                | Read { table_name: "capture_recall_start", column_name: "card_id" | "started_at_completion" }
                | Read { table_name: "queue_pending", column_name: "card_id" | "availability" }
                | Read { table_name: "prepared_queue", column_name: "card_id" | "availability_version" | "active" | "tactic_source" | "tactic_hold_until" }),
        "capture_candidate_marker_insert" | "capture_candidate_marker_update" => matches!(context.action,
            Select
                | Read { table_name: "capture_recall", column_name: "card_id" }
                | Read { table_name: "capture_recall_candidate_input", column_name: "card_id" | "started_at_completion" }
                | Read { table_name: "capture_recall_candidates", column_name: "card_id" }
                | Insert { table_name: "capture_recall_candidates" }
                | Delete { table_name: "capture_recall_candidates" }),
        "capture_candidate_pending_insert" | "capture_candidate_pending_update" => matches!(context.action,
            Select
                | Read { table_name: "queue_pending", column_name: "card_id" }
                | Read { table_name: "capture_recall_candidate_input", column_name: "card_id" | "started_at_completion" }
                | Read { table_name: "capture_recall_candidates", column_name: "card_id" }
                | Insert { table_name: "capture_recall_candidates" }
                | Delete { table_name: "capture_recall_candidates" }),
        "capture_candidate_availability_insert" | "capture_candidate_availability_update" => matches!(context.action,
            Select
                | Read { table_name: "prepared_queue", column_name: "card_id" }
                | Read { table_name: "capture_recall_candidate_input", column_name: "card_id" | "started_at_completion" }
                | Read { table_name: "capture_recall_candidates", column_name: "card_id" }
                | Insert { table_name: "capture_recall_candidates" }
                | Delete { table_name: "capture_recall_candidates" }),
        "capture_candidate_marker_delete" => matches!(context.action,
            Read { table_name: "capture_recall" | "capture_recall_candidates", column_name: "card_id" }
                | Delete { table_name: "capture_recall_candidates" }),
        "capture_candidate_pending_delete" => matches!(context.action,
            Read { table_name: "queue_pending" | "capture_recall_candidates", column_name: "card_id" }
                | Delete { table_name: "capture_recall_candidates" }),
        "capture_candidate_availability_delete" => matches!(context.action,
            Read { table_name: "prepared_queue" | "capture_recall_candidates", column_name: "card_id" }
                | Delete { table_name: "capture_recall_candidates" }),
        _ => return None,
    };
    Some(allowed)
}

#[cfg(test)]
mod tests;
