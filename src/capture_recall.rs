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
mod tests {
    use super::*;
    use crate::{db::Database, queue_store, review, study::{AnswerAction, AnswerIntentV1, Next}};

    fn capture(db: &Connection, card: &str) -> Result<()> {
        let fen = crate::chess::fen(&crate::chess::position("")?);
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'),1)",
            (card, fen),
        )?;
        Ok(())
    }

    #[test]
    fn migration_restores_retained_waiting_capture_reservation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("orphaned-confirmation.sqlite3");
        let mut db = Database::predecessor(&path, 107)?;
        capture(&db, "waiting")?;
        restart(&db, "waiting", 12)?;
        // Reproduce a schema107 waiting capture whose one-shot priority was
        // cancelled by a hold before it was released.
        queue_store::enqueue_capture_recall(&db, "waiting", 10)?;
        db.execute("UPDATE queue_pending SET available_after=-2000000 WHERE card_id='waiting'", [])?;
        db.execute("INSERT INTO study_card_holds VALUES('waiting','2026-12-20')", [])?;
        db.execute("DELETE FROM queue_pending WHERE card_id='waiting'", [])?;
        crate::daily_store::release_tactic_holds(&mut db, "2026-12-21")?;
        assert!(waiting(&db, "waiting")?);
        assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM queue_pending WHERE card_id='waiting')", [], |row| row.get::<_,bool>(0))?);
        drop(db);
        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert!(waiting(&db, "waiting")?);
        assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM capture_recall_candidates WHERE card_id='waiting' AND started_at_completion=12)",
            [], |row| row.get::<_,bool>(0))?);
        assert_eq!(db.query_row(
            "SELECT q.available_after,q.accepted_at,q.obligation,p.reserved,q.availability=p.availability_version
             FROM queue_pending q JOIN prepared_queue p USING(card_id) WHERE q.card_id='waiting'",
            [], |row| Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,Option<i64>>(2)?,row.get::<_,bool>(3)?,row.get::<_,bool>(4)?)),
        )?, (0,0,None,true,true));
        Ok(())
    }

    // A waiting confirmation may have both a pending and an issued record.
    // Each independently shares the authoritative prepared availability.
    fn migration_checks_waiting_reservations(pending_delta: i64, issued_delta: i64) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mixed-confirmation.sqlite3");
        let db = Database::predecessor(&path, 107)?;
        capture(&db, "waiting")?;
        restart(&db, "waiting", 12)?;
        db.execute("INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
            SELECT card_id,kind,availability_version+?1,0,10 FROM prepared_queue WHERE card_id='waiting'",
            [pending_delta])?;
        db.execute("INSERT INTO queue_issued(card_id,kind,availability,schedule,issued_at)
            SELECT card_id,kind,availability_version+?1,schedule_version,11 FROM prepared_queue WHERE card_id='waiting'",
            [issued_delta])?;
        // Exercise transaction rollback after an earlier legitimate repair.
        capture(&db, "orphan")?;
        restart(&db, "orphan", 12)?;
        let reservations = |db: &Connection| -> Result<String> {
            Ok(db.query_row("SELECT json_array(
                (SELECT json_group_array(json_array(card_id,availability,available_after,accepted_at)) FROM queue_pending ORDER BY card_id),
                (SELECT json_group_array(json_array(work,card_id,availability,schedule,issued_at)) FROM queue_issued ORDER BY card_id),
                (SELECT json_group_array(json_array(card_id,after_completion)) FROM capture_recall ORDER BY card_id),
                (SELECT json_group_array(json_array(card_id,reserved,availability_version)) FROM prepared_queue ORDER BY card_id))",
                [], |row| row.get(0))?)
        };
        let before = reservations(&db)?;
        drop(db);
        let result = Database::migrate_games(&path);
        if pending_delta != 0 || issued_delta != 0 {
            assert!(result.as_ref().is_err_and(|error| error.to_string().contains("lacks a coherent reservation")),
                "stale pending delta {pending_delta}, issued delta {issued_delta} must reject migration, got {result:?}");
            let db = Connection::open(&path)?;
            assert_eq!(Database::version(&db)?, 107);
            assert_eq!(reservations(&db)?, before, "failed migration must roll back the orphan repair too");
            assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='capture_recall_candidates')",
                [], |row| row.get::<_,bool>(0))?);
        } else {
            result?;
            let db = Database::init(&path)?;
            assert_eq!(Database::version(&db)?, crate::db::SCHEMA);
            assert_eq!(db.query_row("SELECT count(*) FROM queue_pending", [], |row| row.get::<_,i64>(0))?, 2);
            assert_eq!(db.query_row("SELECT count(*) FROM queue_issued", [], |row| row.get::<_,i64>(0))?, 1);
            assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_candidates", [], |row| row.get::<_,i64>(0))?, 2);
            assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM capture_recall_candidates WHERE card_id='waiting' AND started_at_completion=12)",
                [], |row| row.get::<_,bool>(0))?);
        }
        Ok(())
    }

    #[test]
    fn migration_rejects_stale_pending_despite_matching_issued_confirmation() -> Result<()> {
        migration_checks_waiting_reservations(1, 0)
    }

    #[test]
    fn migration_rejects_stale_issued_despite_matching_pending_confirmation() -> Result<()> {
        migration_checks_waiting_reservations(0, 1)
    }

    #[test]
    fn migration_preserves_matching_mixed_confirmation_reservations() -> Result<()> {
        migration_checks_waiting_reservations(0, 0)
    }

    #[test]
    fn captured_confirmation_requires_three_other_cards_and_preserves_prior_learning() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("recall.sqlite");
        let db = Database::predecessor(&path, 106)?;
        capture(&db, "retained")?;
        db.execute("INSERT INTO learning VALUES('retained',5,3,10,9999999999)", [])?;
        let saved = crate::db::learning_snapshot(&db, "retained")?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        let saved = Some(saved.unwrap().with_retention(crate::learning_store::retention(&db)?)?);
        assert_eq!(saved, crate::db::learning_snapshot(&db, "retained")?);
        db.execute("UPDATE cards SET retired=1 WHERE id='retained'", [])?;
        db.execute("UPDATE cards SET retired=0 WHERE id='retained'", [])?;
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_pending WHERE card_id='retained')",
            [], |row| row.get::<_,bool>(0),
        )?);
        for card in ["a", "b", "c", "d"] {
            capture(&db, card)?;
        }
        let now = chrono::Utc::now().timestamp();
        while !queue_store::seed_batch(&mut db)? {}
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let dataset = crate::db::dataset(&db)?;
        let next = |after| Next { after, dataset: Some(dataset.clone()) };
        let submit = |attempt| AnswerIntentV1 {
            attempt, dataset: dataset.clone(), action: AnswerAction::Play("e2e4".into()),
        };
        let select = |db: &mut Connection, after| review::next_requested(
            db, (next(after), Some(queue_store::TacticSource::Captured)),
        );
        let old = select(&mut db, None)?.expect("retained recall");
        assert_eq!(crate::study_store::test_attempt_card(&db, old.attempt)?, "retained");
        review::answer(&mut db, submit(old.attempt))?;
        assert!(!needs_confirmation(&db, "retained")?);
        assert_ne!(saved, crate::db::learning_snapshot(&db, "retained")?);

        let mut after = Some(old.attempt);
        for card in ["a", "b", "c", "d"] {
            let issued = select(&mut db, after)?.expect("other capture");
            assert_eq!(crate::study_store::test_attempt_card(&db, issued.attempt)?, card);
            review::answer(&mut db, submit(issued.attempt))?;
            let changes = db.total_changes();
            review::answer(&mut db, submit(issued.attempt))?;
            assert_eq!(db.total_changes(), changes);
            assert!(crate::db::prior_review(&db, card)?.is_none());
            assert_eq!(waiting(&db, "a")?, card != "d");
            after = Some(issued.attempt);
        }
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let confirmation = review::next(&mut db, next(after))?.expect("prepared confirmation");
        assert_eq!(crate::study_store::test_attempt_card(&db, confirmation.attempt)?, "a");
        let mut wrong = submit(confirmation.attempt);
        wrong.action = AnswerAction::Play("d2d4".into());
        let correction = review::answer(&mut db, wrong)?.correction.expect("guided correction");
        crate::review::correct_tactic(&mut db, crate::tactic_correction::Command {
            dataset: dataset.clone(), activity: confirmation.attempt, step: correction.step,
            played: correction.guide.expect("issued answer"),
        }, "answer", true)?;
        assert!(waiting(&db, "a")?);
        assert!(crate::db::prior_review(&db, "a")?.is_none());

        let mut after = Some(confirmation.attempt);
        for card in ["b", "c", "d"] {
            let issued = select(&mut db, after)?.expect("other recall");
            assert_eq!(crate::study_store::test_attempt_card(&db, issued.attempt)?, card);
            review::answer(&mut db, submit(issued.attempt))?;
            assert!(crate::db::prior_review(&db, card)?.is_some());
            after = Some(issued.attempt);
        }
        let confirmed = select(&mut db, after)?.expect("retry after three other cards");
        assert_eq!(crate::study_store::test_attempt_card(&db, confirmed.attempt)?, "a");
        review::answer(&mut db, submit(confirmed.attempt))?;
        assert!(crate::db::prior_review(&db, "a")?.is_some());
        Ok(())
    }
}
