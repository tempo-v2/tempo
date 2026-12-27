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
             AND NOT EXISTS(SELECT 1 FROM daily_encounter_head WHERE day=d.day)",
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
            "INSERT INTO daily_encounter_head(day,authoring,revision) VALUES(?1,?2,?3)",
            params![self.day, self.authoring, self.revision],
        )?;
        Ok(true)
    }
}

pub(super) struct Proposal {
    pub(super) basis: Basis,
    pub(super) cards: HashMap<String, f64>,
}

pub(super) fn refresh(
    path: &Path,
    writer: &Writer,
    stop: &watch::Receiver<bool>,
    key: &str,
    deadline: Instant,
) -> Result<bool> {
    let stopped = || Instant::now() >= deadline || *stop.borrow();
    let db = capture_before(path, deadline, Some(stop))?;
    limit_capture(&db, deadline, Some(stop));
    let tx = db.unchecked_transaction()?;
    let Some(basis) = Basis::pending(&tx, key)? else {
        return Ok(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM daily_day WHERE day=?1)",
            [key],
            |r| r.get(0),
        )?);
    };
    let mut positions = HashSet::new();
    let mut keys = Vec::new();
    let mut bytes = 0;
    {
        let mut query =
            tx.prepare("SELECT id,position_id FROM active_cards WHERE kind='opening'")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let (card, position): (String, String) = (row.get(0)?, row.get(1)?);
            bytes += card.len() + 2 * position.len() + 3 * size_of::<String>();
            ensure!(
                bytes <= CAPTURE_BYTES && !stopped(),
                "Encounter keys exceeded capture budget"
            );
            positions.insert(position.clone());
            keys.push((card, position));
        }
    }
    let scores = games::encounter_scores(&tx, key.parse()?, &positions, &stopped)?;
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
        let removed = writer.forecast(deadline, Some(stop), move |db| {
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
        writer.forecast(deadline, Some(stop), move |db| {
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
        match forecast::publish(
            path,
            writer,
            key,
            deadline,
            Some(stop),
            forecast::Rank::Personal(&proposal),
        )? {
            Delivery::Busy => std::thread::sleep(Duration::from_millis(150)),
            Delivery::Stale => anyhow::bail!("Encounter basis changed"),
            Delivery::Published => return Ok(true),
            _ => anyhow::bail!("Unexpected encounter delivery"),
        }
    }
    anyhow::bail!("Encounter publication timed out")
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
        let result =
            tokio::task::spawn_blocking(move || refresh(&db, &owner, &cancel, &today, deadline))
                .await;
        match result {
            Ok(Ok(true)) => {
                finished = Some(key);
                limit = None;
            }
            Ok(Ok(false)) => {
                limit = None;
            }
            error => {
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
