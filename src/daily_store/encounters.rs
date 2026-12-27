//! One optional daily capture. Only a complete publication is visible to Queue.
use super::*;
use crate::{daily_forecast::Delivery, games};
use std::path::PathBuf;
use tokio::sync::watch;

#[derive(Clone, PartialEq)]
pub(super) struct Basis {
    dataset: String,
    day: String,
    pub(super) authoring: i64,
    revision: i64,
}

impl Basis {
    fn pending(db: &Connection, day: &str) -> Result<Option<Self>> {
        let Some((dataset, authoring)) = db
            .query_row(
                "SELECT (SELECT dataset FROM metadata), c.authoring
             FROM daily_clock c JOIN daily_day d ON d.day=c.current_day
             WHERE d.day=?1 AND d.mode='maia'
             AND EXISTS(SELECT 1 FROM daily_encounter_head WHERE day=d.day AND authoring=-2)",
                [day],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            dataset,
            day: day.to_owned(),
            authoring,
            revision: games::coverage_archive_revision(db)?,
        }))
    }

    pub(super) fn activate(&self, db: &Connection) -> Result<bool> {
        if day_at(Utc::now().timestamp())? != self.day
            || Self::pending(db, &self.day)?.as_ref() != Some(self)
        {
            return Ok(false);
        }
        db.execute(
            "UPDATE daily_encounter_head SET authoring=?2,revision=?3 WHERE day=?1 AND authoring=-2",
            params![self.day, self.authoring, self.revision],
        )?;
        Ok(true)
    }
}

pub(super) struct Proposal {
    pub(super) basis: Basis,
    pub(super) cards: HashMap<String, f64>,
}

// The optional writer has one pending slot shared with Maia. Re-offer only
// an unclaimed callback, retaining the physical capture and original deadline.
fn write<T: Send + 'static>(
    writer: &Writer,
    deadline: Instant,
    stop: &watch::Receiver<bool>,
    apply: impl FnOnce(&mut Connection) -> Result<T> + Send + Clone + 'static,
) -> Result<T> {
    loop {
        match forecast::write(writer, deadline, Some(stop), apply.clone()) {
            Err(e)
                if e.is::<crate::writer::Unavailable>()
                    && Instant::now() < deadline
                    && !*stop.borrow() =>
            {
                std::thread::sleep(
                    Duration::from_millis(20)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            result => return result,
        }
    }
}

pub(super) fn refresh(
    path: &Path,
    writer: &Writer,
    stop: &watch::Receiver<bool>,
    key: &str,
    deadline: Instant,
) -> Result<bool> {
    let db = capture_before(path, deadline, Some(stop))?;
    limit_capture(&db, deadline, Some(stop));
    // Reserve before archive access. Interrupted captures cannot be mistaken
    // for completed scores, or repeatedly spend the budget across restarts.
    let eligibility: Option<bool> = db
        .query_row(
            "SELECT mode='maia' AND NOT EXISTS(SELECT 1 FROM daily_encounter_head WHERE day=?1)
         FROM daily_day WHERE day=?1",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    if eligibility != Some(true) {
        return Ok(eligibility.is_some());
    }
    let today = key.to_owned();
    write(writer, deadline, stop, move |db| {
        ensure!(
            day_at(Utc::now().timestamp())? == today
                && db.execute(
                    "INSERT INTO daily_encounter_head(day,authoring,revision)
           SELECT day,-2,-1 FROM daily_day WHERE day=?1 AND mode='maia'
           AND day=(SELECT current_day FROM daily_clock) ON CONFLICT(day) DO NOTHING",
                    [&today]
                )? == 1,
            "Daily encounter admission unavailable"
        );
        Ok(())
    })?;
    drop(db);
    let mut budget = games::MainlineBudget::default();
    // Only this live claim can coalesce a racing import. Both attempts share
    // the original deadline and archive budget, including skipped records.
    for _ in 0..2 {
        if capture(path, writer, stop, key, deadline, &mut budget)? {
            return Ok(true);
        }
    }
    anyhow::bail!("Encounter evidence changed twice")
}

fn capture(
    path: &Path,
    writer: &Writer,
    stop: &watch::Receiver<bool>,
    key: &str,
    deadline: Instant,
    budget: &mut games::MainlineBudget,
) -> Result<bool> {
    let stopped = || Instant::now() >= deadline || *stop.borrow();
    let db = capture_before(path, deadline, Some(stop))?;
    limit_capture(&db, deadline, Some(stop));
    let tx = db.unchecked_transaction()?;
    let basis = Basis::pending(&tx, key)?.context("Encounter claim lost")?;
    let keys = crate::opening_catalog::encounter_keys(&tx, &mut budget.remaining, &stopped)?;
    let positions = keys.iter().map(|(_, pos)| pos.clone()).collect();
    let scores =
        encounter_policy::encounter_scores(&tx, key.parse()?, &positions, budget, &stopped)?;
    tx.commit()?;
    drop(db);
    let cards = keys
        .into_iter()
        .filter_map(|(card, pos)| scores.get(&pos).map(|s| (card, *s)))
        .collect();
    // One physical producer. Discard interrupted staging and expired generations
    // before reusing this day's keys. Never clear a published current day.
    loop {
        let today = key.to_owned();
        let removed = write(writer, deadline, stop, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            ensure!(
                day_at(Utc::now().timestamp())? == today && Basis::pending(&tx, &today)?.is_some(),
                "Encounter capture superseded"
            );
            let count = tx.execute(
                "DELETE FROM daily_encounter WHERE rowid IN
                (SELECT rowid FROM daily_encounter WHERE day<=?1 LIMIT 64)",
                [&today],
            )?;
            tx.execute(
                "DELETE FROM daily_encounter_head WHERE day IN
                (SELECT day FROM daily_encounter_head WHERE day<?1 LIMIT 64)",
                [&today],
            )?;
            tx.commit()?;
            Ok(count)
        })?;
        if removed < BATCH {
            break;
        }
    }
    let rows: Vec<_> = scores.into_iter().collect();
    for chunk in rows.chunks(BATCH) {
        let batch = chunk.to_vec();
        let today = key.to_owned();
        write(writer, deadline, stop, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO daily_encounter(day,position,score) VALUES(?1,?2,?3)",
            )?;
            for (position, score) in batch {
                insert.execute(params![today, position, score])?;
            }
            drop(insert);
            tx.commit()?;
            Ok(())
        })?;
    }
    let proposal = Proposal { basis, cards };
    while !stopped() {
        // An active focus owns its own order. Publish evidence only while
        // that scope still holds. Leaving focus rebuilds ordinary slots.
        if focus::scope(&capture_before(path, deadline, Some(stop))?, key)?.is_some() {
            let basis = proposal.basis.clone();
            if let Some(published) = write(writer, deadline, stop, move |db| {
                let tx = db.transaction_with_behavior(Immediate)?;
                if focus::scope(&tx, &basis.day)?.is_none() {
                    return Ok(None);
                }
                if !basis.activate(&tx)? {
                    return Ok(Some(false));
                }
                tx.commit()?;
                Ok(Some(true))
            })? {
                return Ok(published);
            }
        }

        match forecast::publish(
            path,
            writer,
            key,
            deadline,
            Some(stop),
            forecast::Rank::Personal(&proposal),
        ) {
            Err(error) if error.is::<crate::writer::Unavailable>() => std::thread::sleep(
                Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
            ),
            Err(error) => return Err(error),
            Ok(Delivery::Busy) => std::thread::sleep(
                Duration::from_millis(150).min(deadline.saturating_duration_since(Instant::now())),
            ),
            Ok(Delivery::Stale) => return Ok(false),
            Ok(Delivery::Published) => return Ok(true),
            _ => anyhow::bail!("Unexpected encounter delivery"),
        }
    }
    anyhow::bail!("Encounter publication timed out")
}

#[cfg(test)]
thread_local! {
    pub(super) static DISPATCHED: std::cell::Cell<Option<tokio::sync::oneshot::Sender<()>>> = const { std::cell::Cell::new(None) };
}

// The supervisor permits only one live capture. Do not enqueue behind
// unrelated blocking jobs, even when the original budget has nearly expired.
// The completion channel wakes the supervisor without tying up a runtime
// worker. Keep ownership through the physical join, including after shutdown.
async fn refresh_turn(
    path: PathBuf,
    writer: Writer,
    stop: watch::Receiver<bool>,
    day: String,
    deadline: Instant,
) -> Result<bool> {
    let (finished, completion) = tokio::sync::oneshot::channel();
    // Writer::forecast waits on the originating runtime for admitted writes.
    let runtime = tokio::runtime::Handle::current();
    let worker = std::thread::Builder::new()
        .name("daily-encounters".into())
        .spawn(move || {
            let _entered = runtime.enter();
            let result = refresh(&path, &writer, &stop, &day, deadline);
            let _ = finished.send(());
            result
        })?;
    let _ = completion.await;
    worker.join().map_err(|_| anyhow::anyhow!("Encounter capture panicked"))?
}

pub(crate) async fn run(path: PathBuf, writer: Writer, mut stop: watch::Receiver<bool>) {
    let mut finished = None;
    let mut limit = None;
    loop {
        tokio::select! {
            _=stop.wait_for(|done|*done)=>break,
            _=tokio::time::sleep(Duration::from_secs(2))=>{}
        }
        let Ok(key) = day_at(Utc::now().timestamp()) else {
            continue;
        };
        if finished.as_ref() == Some(&key) {
            continue;
        }
        let (db, owner, cancel, today) = (path.clone(), writer.clone(), stop.clone(), key.clone());
        let deadline = limit.unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
        #[cfg(test)]
        if let Some(signal) = DISPATCHED.take() {
            let _ = signal.send(());
        }
        match refresh_turn(db, owner, cancel, today, deadline).await {
            Ok(true) => {
                finished = Some(key);
                limit = None;
            }
            Ok(false) => {
                limit = None;
            }
            Err(error) => {
                eprintln!("Daily encounter ranking unavailable: {error:?}");
                if Instant::now() >= deadline {
                    finished = Some(key);
                    limit = None;
                } else {
                    limit = Some(deadline);
                }
            }
        }
    }
}
