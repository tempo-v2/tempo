//! Optional, resumable intake of retained capture addresses. The composition
//! layer calls one bounded turn inside its writer transaction; no foreground
//! command or startup waits for this worker.
use anyhow::{Context, Result};
use rand::Rng;
use rusqlite::Connection;

const PAGE: usize = 4;

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Turn {
    pub examined: usize,
    pub scan_done: bool,
    pub deferred: usize,
    pub covered: Vec<crate::capture_recall::Obligation>,
    pub confirmed: Vec<(String, String, i64)>,
}

fn defer(db: &Connection, card: &str, active: bool) -> Result<()> {
    let retry: i64 = db.query_row(
        "UPDATE capture_recall_backfill_state SET next_retry=next_retry+1 WHERE singleton=1 RETURNING next_retry",
        [], |r| r.get(0),
    )?;
    db.execute(
        "INSERT INTO capture_recall_backfill_pending(card,retry,reason) VALUES(?1,?2,?3)
         ON CONFLICT(card) DO UPDATE SET retry=excluded.retry,reason=excluded.reason",
        (card, retry, if active { "active_unresolved" } else { "inactive" }),
    )?;
    Ok(())
}

/// Inspect one address only. Failed or currently unavailable publications are
/// retained for retry; a successful intake does not touch the prior schedule.
fn admit(db: &Connection, card: &str, required_intake: bool) -> Result<(bool, Option<crate::capture_recall::Obligation>, Option<(String, String, i64)>)> {
    if !required_intake && db.query_row("SELECT EXISTS(SELECT 1 FROM capture_recall_required_intake INDEXED BY capture_recall_required_intake_card WHERE card=?1)", [card], |r| r.get::<_,bool>(0))? {
        return Ok((false, None, None));
    }
    if !crate::catalog::study_available(db, card)? {
        if !required_intake { db.execute("DELETE FROM capture_recall_backfill_pending WHERE card=?1", [card])?; }
        return Ok((false, None, None));
    }
    let Some(version) = crate::full_line_store::published_version(db, card)? else {
        if !required_intake { defer(db, card, true)?; }
        return Ok((false, None, None));
    };
    let Some(target) = crate::catalog::verified_tactic_target(db, card, &version)? else {
        if !required_intake { defer(db, card, true)?; }
        return Ok((false, None, None));
    };
    let already = crate::capture_recall::get(db, card)?;
    if let Some(existing) = already {
        if existing.version != version {
            let basis = crate::opening_retry::completion_basis(db)?;
            let required = rand::rng().random_range(3..=15);
            crate::capture_recall::replace_version(db, &existing, &target, basis, required)?
                .context("capture recall changed during version transition")?;
        }
    } else if crate::capture_recall::confirmed(db, card, &version)? {
        let crate::capture_recall::PublicationDecision::Confirmed { version, generation } =
            crate::capture_recall::publication_intent(db, card, Some(&version), true)?
        else { anyhow::bail!("Confirmed recall identity changed during intake"); };
        if !required_intake { db.execute("DELETE FROM capture_recall_backfill_pending WHERE card=?1", [card])?; }
        return Ok((true, None, Some((card.to_owned(), version, generation))));
    } else if crate::db::prior_review(db, card)?.is_some() {
        let after = crate::opening_retry::completion_basis(db)?;
        let required = rand::rng().random_range(3..=15);
        crate::capture_recall::create_confirmation_verified(db, &target, after, required)?;
    } else {
        crate::capture_recall::create_introduction_verified(db, &target)?;
    }
    if !required_intake { db.execute("DELETE FROM capture_recall_backfill_pending WHERE card=?1", [card])?; }
    let current = crate::capture_recall::get(db, card)?.context("capture recall intake lost its addressed obligation")?;
    Ok((true, Some(current), None))
}

/// At most four indexed card addresses per turn. The caller must atomically
/// commit the result, including any Queue projection of admitted obligations.
pub(crate) fn turn(db: &Connection) -> Result<Turn> {
    let next_lane: u8 = db.query_row("SELECT next_lane FROM capture_recall_intake_scheduler WHERE singleton=1", [], |r| r.get(0))?;
    // Required receipt lanes never read the optional scan cursor.
    let scan_done = false;
    let required: Vec<(i64, String, Option<String>, Option<i64>, Option<u8>, Option<i64>)> = if next_lane == 0 {
        let mut query = db.prepare_cached("SELECT attempt,card,version,basis,required,generation FROM capture_recall_required_intake INDEXED BY capture_recall_required_intake_ready WHERE dormant=0 ORDER BY attempt LIMIT ?1")?;
        let rows = query.query_map([PAGE as i64], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    } else { Vec::new() };
    if !required.is_empty() {
        let mut covered = Vec::new();
        let mut confirmed = Vec::new();
        let mut deferred = 0;
        for (attempt, card, version, basis, spacing, generation) in &required {
            let (settled, obligation, prior_confirmation) = if let (Some(version), Some(basis), Some(spacing), Some(generation)) = (version, basis, spacing, generation) {
                let current = crate::capture_recall::get(db, card)?;
                let published = crate::full_line_store::published_version(db, card)?;
                if published.as_deref().is_some_and(|current_version| current_version != version) {
                    // The accepted predecessor board cannot establish recall of a
                    // later publication. Retire only this obsolete receipt; the
                    // addressed publication intent owns the new version.
                    (true, None, None)
                } else if *generation == 0 && current.is_none() && !crate::capture_recall::confirmed(db, card, version)? {
                    if let Some(target) = crate::catalog::verified_tactic_target(db, card, version)? {
                        crate::capture_recall::create_confirmation_verified(db, &target, *basis, *spacing)?;
                        (true, crate::capture_recall::get(db, card)?, None)
                    } else { (false, None, None) }
                } else { (true, current, None) }
            } else { admit(db, card, true)? };
            if !settled { deferred += 1; }
            if let Some(obligation) = obligation { covered.push(obligation); }
            if let Some(prior_confirmation) = prior_confirmation { confirmed.push(prior_confirmation); }
            if !settled {
                let dormant = if crate::catalog::study_available(db, card)? { 2 } else { 1 };
                db.execute("UPDATE capture_recall_required_intake SET dormant=?2 WHERE attempt=?1", (attempt,dormant))?;
                if dormant == 1 { db.execute("UPDATE capture_recall_publication_intake SET dormant=0 WHERE card=?1 AND dormant=1", [card])?; }
            }
            if settled {
                db.execute("DELETE FROM capture_recall_required_intake WHERE attempt=?1 AND card=?2", (attempt, card))?;
                db.execute("UPDATE capture_recall_publication_intake SET dormant=0 WHERE card=?1 AND dormant=1", [card])?;
            }
            if version.is_some() && (settled || !crate::catalog::study_available(db, card)?) {
                crate::queue_store::finish_capture_intake_tracking(db, *attempt)?;
            }
        }
        db.execute("UPDATE capture_recall_intake_scheduler SET next_lane=1 WHERE singleton=1", [])?;
        return Ok(Turn { examined: required.len(), scan_done, deferred, covered, confirmed });
    }
    let publications: Vec<String> = if next_lane != 2 {
        let mut query = db.prepare_cached("SELECT card FROM capture_recall_publication_intake INDEXED BY capture_recall_publication_ready WHERE dormant=0 ORDER BY card LIMIT ?1")?;
        let rows = query.query_map([PAGE as i64], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    } else { Vec::new() };
    if !publications.is_empty() {
        let mut covered = Vec::new();
        let mut confirmed = Vec::new();
        let mut deferred = 0;
        for card in &publications {
            {
                let active = crate::catalog::study_available(db, card)?;
                let mut query = db.prepare_cached("SELECT attempt,version IS NOT NULL FROM capture_recall_required_intake INDEXED BY capture_recall_required_intake_card WHERE card=?1 AND dormant!=0 AND (?3 OR dormant=2) ORDER BY attempt LIMIT ?2")?;
                let attempts = query.query_map((card, PAGE as i64, active), |r| Ok((r.get::<_,i64>(0)?, r.get::<_,bool>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
                drop(query);
                for (attempt, tracked) in attempts {
                    db.execute("UPDATE capture_recall_required_intake SET dormant=0 WHERE attempt=?1 AND dormant!=0", [attempt])?;
                    if tracked && crate::catalog::study_available(db, card)? { crate::queue_store::track_capture_intake(db, attempt)?; }
                }
            }
            let active = crate::catalog::study_available(db, card)?;
            let blocked: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM capture_recall_required_intake INDEXED BY capture_recall_required_intake_card WHERE card=?1 AND (dormant!=1 OR ?2))", (card, active), |r| r.get(0))?;
            let (settled, obligation, prior_confirmation) = if blocked { (false, None, None) } else { admit(db, card, true)? };
            if !settled { deferred += 1; }
            if let Some(obligation) = obligation { covered.push(obligation); }
            if let Some(prior_confirmation) = prior_confirmation { confirmed.push(prior_confirmation); }
            if !blocked && (settled || !crate::catalog::study_available(db, card)?) {
                db.execute("DELETE FROM capture_recall_publication_intake WHERE card=?1", [card])?;
            } else {
                db.execute("UPDATE capture_recall_publication_intake SET dormant=1 WHERE card=?1", [card])?;
            }
        }
        db.execute("UPDATE capture_recall_intake_scheduler SET next_lane=2 WHERE singleton=1", [])?;
        return Ok(Turn { examined: publications.len(), scan_done, deferred, covered, confirmed });
    }
    let scan: rusqlite::Result<(String, bool)> = db.query_row("SELECT cursor,scan_done FROM capture_recall_backfill_state WHERE singleton=1", [], |r| Ok((r.get(0)?, r.get(1)?)));
    let (cursor, scan_done) = match scan {
        Ok(value) => value,
        Err(error) => {
            let waiting: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM capture_recall_required_intake INDEXED BY capture_recall_required_intake_ready WHERE dormant=0 LIMIT 1) OR EXISTS(SELECT 1 FROM capture_recall_publication_intake INDEXED BY capture_recall_publication_ready WHERE dormant=0 LIMIT 1)", [], |r| r.get(0))?;
            if waiting && next_lane != 0 {
                db.execute("UPDATE capture_recall_intake_scheduler SET next_lane=0 WHERE singleton=1", [])?;
                return turn(db);
            }
            return Err(error.into());
        }
    };
    let scan_cards = || -> Result<Vec<String>> { Ok(if !scan_done {
        let mut q = db.prepare_cached(
            "SELECT id FROM cards INDEXED BY capture_recall_backfill_cards
             WHERE kind='tactic' AND tactic_captured=1 AND id>?1 ORDER BY id LIMIT ?2",
        )?;
        let rows = q.query_map((&cursor, PAGE as i64), |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    } else {
        let mut q = db.prepare_cached(
            "SELECT card FROM capture_recall_backfill_pending INDEXED BY capture_recall_backfill_retry
             WHERE reason='active_unresolved' ORDER BY retry,card LIMIT ?1",
        )?;
        let rows = q.query_map([PAGE as i64], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    }) };
    let cards = match scan_cards() {
        Ok(cards) => cards,
        Err(error) => {
            let waiting: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM capture_recall_required_intake INDEXED BY capture_recall_required_intake_ready WHERE dormant=0 LIMIT 1) OR EXISTS(SELECT 1 FROM capture_recall_publication_intake INDEXED BY capture_recall_publication_ready WHERE dormant=0 LIMIT 1)", [], |r| r.get(0))?;
            if waiting && next_lane != 0 {
                db.execute("UPDATE capture_recall_intake_scheduler SET next_lane=0 WHERE singleton=1", [])?;
                return turn(db);
            }
            return Err(error);
        }
    };
    db.execute_batch("SAVEPOINT optional_capture_scan")?;
    let result = (|| -> Result<Turn> {
        let mut deferred = 0;
        let mut covered = Vec::new();
        let mut confirmed = Vec::new();
        for card in &cards {
            let (settled, obligation, prior_confirmation) = admit(db, card, false)?;
            if !settled { deferred += 1; }
            if let Some(obligation) = obligation { covered.push(obligation); }
            if let Some(prior_confirmation) = prior_confirmation { confirmed.push(prior_confirmation); }
            if !scan_done {
                db.execute("UPDATE capture_recall_backfill_state SET cursor=?1 WHERE singleton=1", [card])?;
            }
        }
        let done = scan_done || cards.len() < PAGE;
        if done && !scan_done {
            db.execute("UPDATE capture_recall_backfill_state SET scan_done=1 WHERE singleton=1", [])?;
        }
        if next_lane != 0 {
            db.execute("UPDATE capture_recall_intake_scheduler SET next_lane=0 WHERE singleton=1", [])?;
        }
        Ok(Turn { examined: cards.len(), scan_done: done, deferred, covered, confirmed })
    })();
    match result {
        Ok(turn) => { db.execute_batch("RELEASE optional_capture_scan")?; Ok(turn) }
        Err(error) => {
            db.execute_batch("ROLLBACK TO optional_capture_scan; RELEASE optional_capture_scan")?;
            let waiting: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM capture_recall_required_intake INDEXED BY capture_recall_required_intake_ready WHERE dormant=0 LIMIT 1) OR EXISTS(SELECT 1 FROM capture_recall_publication_intake INDEXED BY capture_recall_publication_ready WHERE dormant=0 LIMIT 1)", [], |r| r.get(0))?;
            if waiting && next_lane != 0 {
                db.execute("UPDATE capture_recall_intake_scheduler SET next_lane=0 WHERE singleton=1", [])?;
                return turn(db);
            }
            Err(error)
        }
    }
}

/// Independently paced intake. A failed optional turn never holds the Study
/// planner or an accepted foreground command.
pub(crate) async fn run(writer: crate::writer::Writer, mut shutdown: tokio::sync::watch::Receiver<bool>) {
    use std::time::{Duration, Instant};
    while !*shutdown.borrow() {
        let worker = writer.clone();
        let result = tokio::task::spawn_blocking(move || {
            worker.archive_write(Instant::now() + Duration::from_secs(2), |tx| {
                let turn = turn(tx)?;
                for obligation in &turn.covered {
                    crate::queue_store::sync_capture_recall(tx, &crate::capture_recall::queue_availability(obligation), true)?;
                }
                for (card, version, generation) in &turn.confirmed {
                    crate::queue_store::resume_confirmed_publication(tx, card, version, *generation)?;
                }
                Ok((turn.scan_done, turn.examined, turn.deferred))
            })
        }).await;
        let delay = match result {
            Ok(Ok((false, _, _))) => Duration::from_millis(250),
            Ok(Ok((true, examined, deferred))) if examined > deferred => Duration::from_millis(250),
            Ok(Ok((true, _, _))) => Duration::from_secs(15),
            Ok(Err(error)) => {
                if !error.is::<crate::writer::Unavailable>() {
                    eprintln!("Captured recall intake could not advance: {error:#}");
                }
                Duration::from_secs(2)
            }
            Err(error) => {
                eprintln!("Captured recall intake worker failed: {error}");
                Duration::from_secs(2)
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(delay) => {},
            _ = shutdown.changed() => {},
        }
    }
}
