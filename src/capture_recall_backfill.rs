//! Optional, resumable intake of retained capture addresses. The composition
//! layer calls one bounded turn inside its writer transaction; no foreground
//! command or startup waits for this worker.
use anyhow::{Context, Result};
use rand::Rng;
use rusqlite::{Connection, OptionalExtension};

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
fn admit(db: &Connection, card: &str) -> Result<(bool, Option<crate::capture_recall::Obligation>, Option<(String, String, i64)>)> {
    if !crate::catalog::study_available(db, card)? {
        defer(db, card, false)?;
        return Ok((false, None, None));
    }
    let Some(version) = crate::full_line_store::published_version(db, card)? else {
        defer(db, card, true)?;
        return Ok((false, None, None));
    };
    let already = crate::capture_recall::get(db, card)?;
    if let Some(existing) = already {
        if existing.version != version {
            let basis = crate::opening_retry::completion_basis(db)?;
            let required = rand::rng().random_range(3..=15);
            crate::capture_recall::replace_version(db, &existing, &version, basis, required)?
                .context("capture recall changed during version transition")?;
        }
    } else if crate::capture_recall::confirmed(db, card, &version)? {
        let crate::capture_recall::PublicationDecision::Confirmed { version, generation } =
            crate::capture_recall::publication_intent(db, card, Some(&version), true)?
        else { anyhow::bail!("Confirmed recall identity changed during intake"); };
        db.execute("DELETE FROM capture_recall_backfill_pending WHERE card=?1", [card])?;
        return Ok((true, None, Some((card.to_owned(), version, generation))));
    } else if crate::db::prior_review(db, card)?.is_some() {
        let after = crate::opening_retry::completion_basis(db)?;
        let required = rand::rng().random_range(3..=15);
        crate::capture_recall::create_confirmation(db, card, &version, after, required)?;
    } else {
        crate::capture_recall::create_introduction(db, card, &version)?;
    }
    db.execute("DELETE FROM capture_recall_backfill_pending WHERE card=?1", [card])?;
    let current = crate::capture_recall::get(db, card)?.context("capture recall intake lost its addressed obligation")?;
    Ok((true, Some(current), None))
}

/// At most four indexed card addresses per turn. The caller must atomically
/// commit the result, including any Queue projection of admitted obligations.
pub(crate) fn turn(db: &Connection) -> Result<Turn> {
    let (cursor, scan_done): (String, bool) = db.query_row(
        "SELECT cursor,scan_done FROM capture_recall_backfill_state WHERE singleton=1", [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let cards: Vec<String> = if !scan_done {
        let mut q = db.prepare_cached(
            "SELECT id FROM cards INDEXED BY capture_recall_backfill_cards
             WHERE kind='tactic' AND tactic_captured=1 AND id>?1 ORDER BY id LIMIT ?2",
        )?;
        let rows = q.query_map((&cursor, PAGE as i64), |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    } else {
        let mut q = db.prepare_cached(
            "SELECT card FROM capture_recall_backfill_pending INDEXED BY capture_recall_backfill_retry
             ORDER BY retry,card LIMIT ?1",
        )?;
        let rows = q.query_map([PAGE as i64], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut deferred = 0;
    let mut covered = Vec::new();
    let mut confirmed = Vec::new();
    for card in &cards {
        let (settled, obligation, prior_confirmation) = admit(db, card)?;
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
    Ok(Turn { examined: cards.len(), scan_done: done, deferred, covered, confirmed })
}

/// New authoritative publication/activation events enqueue their exact
/// address; retry rotation ensures unavailable cards cannot starve others.
pub(crate) fn enqueue(db: &Connection, card: &str) -> Result<()> {
    let captured: Option<bool> = db.query_row(
        "SELECT tactic_captured=1 AND kind='tactic' FROM cards WHERE id=?1", [card], |r| r.get(0),
    ).optional()?;
    if captured == Some(true) { defer(db, card, crate::catalog::study_available(db, card)?)?; }
    Ok(())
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
                Ok((turn.scan_done, turn.examined))
            })
        }).await;
        let delay = match result {
            Ok(Ok((false, _))) => Duration::from_millis(250),
            Ok(Ok((true, _))) => Duration::from_secs(15),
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
