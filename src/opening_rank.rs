//! Reader and staged writer for the Coverage due-review order.
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};

pub fn active_bank(db: &Connection) -> Result<&'static str> {
    let value: i64 = db.query_row(
        "SELECT bank FROM forecast_order_state WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    Ok(if value == 0 { "a" } else { "b" })
}

#[derive(Clone, PartialEq)]
struct Placement {
    rank: Option<i64>,
    scope: Option<String>,
    slot: Option<i64>,
}

pub struct StagedOrder {
    inactive: &'static str,
    changes: Vec<(String, Placement)>,
}
impl StagedOrder {
    // Run under a consistent read snapshot, outside the shared writer.
    pub fn prepare_until(
        db: &Connection,
        report: &str,
        reach: &std::collections::HashMap<String, f64>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Self> {
        ensure!(reach.len() <= 4096, "Forecast exceeds supported rank depth");
        ensure!(
            crate::queue_projection::prepared(db)?,
            "Study is preparing. Retry after preparation completes."
        );
        let active = active_bank(db)?;
        let inactive = if active == "a" { "b" } else { "a" };
        let mut next: i64 = db.query_row(&format!(
            "SELECT coalesce(max(coalesce(rank_{active},rank)),0) FROM prepared_queue WHERE kind='opening'"
        ), [], |row| row.get(0))?;
        let mut addressed = db.prepare(&format!(
            "SELECT coalesce(rank_{active},rank) FROM prepared_queue WHERE card_id=?1 AND kind='opening'"
        ))?;
        let mut reached: Vec<_> = reach.iter().collect();
        reached.sort_unstable_by_key(|(id, _)| *id);
        let mut cards = Vec::with_capacity(reached.len());
        for (id, probability) in reached {
            ensure!(!stopped(), crate::writer::Unavailable);
            let rank = addressed.query_row([id], |row| row.get::<_, Option<i64>>(0))?;
            let slot = rank.unwrap_or_else(|| {
                next += 1;
                next
            });
            cards.push((id.clone(), slot, *probability));
        }
        let mut slots: Vec<_> = cards.iter().map(|(_, slot, _)| *slot).collect();
        slots.sort_unstable();
        cards.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
        let changes = cards
            .into_iter()
            .zip(slots)
            .enumerate()
            .map(|(local, ((id, _, _), rank))| {
                (
                    id,
                    Placement {
                        rank: Some(rank),
                        scope: Some(report.into()),
                        slot: Some(local as i64),
                    },
                )
            })
            .collect();
        Ok(Self { inactive, changes })
    }

    pub fn stage(
        self,
        writer: &crate::writer::Writer,
        deadline: std::time::Instant,
        dataset: &str,
    ) -> Result<StagedBank> {
        let bank = self.inactive;
        let active = if bank == "a" { "b" } else { "a" };
        let reconcile = format!(
            "UPDATE prepared_queue SET rank_{bank}=rank_{active},scope_{bank}=scope_{active},slot_{bank}=slot_{active}
             WHERE card_id IN (SELECT card_id FROM prepared_queue INDEXED BY forecast_bank_difference
               WHERE rank_a IS NOT rank_b OR scope_a IS NOT scope_b OR slot_a IS NOT slot_b LIMIT 128)"
        );
        loop {
            let sql = reconcile.clone();
            let dataset = dataset.to_owned();
            let rows = writer.background_until(deadline, move |db| {
                let tx = db.transaction()?;
                crate::db::check_dataset(&tx, &dataset)?;
                let rows = tx.execute(&sql, [])?;
                tx.commit()?;
                Ok(rows)
            })?;
            if rows < 128 {
                break;
            }
        }
        let sql = format!(
            "UPDATE prepared_queue SET rank_{bank}=?1,scope_{bank}=?2,slot_{bank}=?3 WHERE card_id=?4"
        );
        for chunk in self.changes.chunks(128) {
            let rows = chunk.to_vec();
            let update = sql.clone();
            let dataset = dataset.to_owned();
            writer.background_until(deadline, move |db| {
                let tx = db.transaction()?;
                crate::db::check_dataset(&tx, &dataset)?;
                {
                    let mut stmt = tx.prepare_cached(&update)?;
                    for (card, p) in &rows {
                        ensure!(
                            stmt.execute(params![p.rank, p.scope, p.slot, card])? == 1,
                            "Prepared card changed during ranking."
                        );
                    }
                }
                tx.commit()?;
                Ok(())
            })?;
        }
        Ok(StagedBank(i64::from(bank == "b")))
    }
}

pub struct StagedBank(i64);

impl StagedBank {
    pub fn publish(self, transaction: &rusqlite::Transaction<'_>) -> Result<()> {
        ensure!(
            transaction.execute(
                "UPDATE forecast_order_state SET bank=?1 WHERE singleton=1 AND bank<>?1",
                [self.0],
            )? == 1,
            "Opening order changed during Apply"
        );
        Ok(())
    }
}

#[cfg(test)]
mod apply_tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn rank_preparation_seeks_only_the_forecast_cards_and_peak() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let db = crate::db::Database::init(&directory.path().join("rank.sqlite3"))?;
        db.execute_batch(
            "PRAGMA foreign_keys=OFF;
        UPDATE prepared_queue_state SET ready=1;
        INSERT INTO prepared_queue(card_id,kind,active,reserved,rank) VALUES
            ('old','opening',1,0,2),('new','opening',1,0,NULL),('outside','opening',0,0,100);",
        )?;
        let reach = [("new".to_owned(), 0.75), ("old".to_owned(), 0.25)].into();
        let steps = Arc::new(AtomicUsize::new(0));
        let observe = || -> Result<usize> {
            let counter = steps.clone();
            counter.store(0, Ordering::Relaxed);
            db.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            );
            let plan = StagedOrder::prepare_until(&db, "report", &reach, &|| false)?;
            db.progress_handler(0, None::<fn() -> bool>);
            assert_eq!(
                plan.changes
                    .iter()
                    .map(|(id, p)| (id.as_str(), p.rank))
                    .collect::<Vec<_>>(),
                [("new", Some(2)), ("old", Some(101))]
            );
            Ok(steps.load(Ordering::Relaxed))
        };
        let before = observe()?;
        db.execute_batch("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<20000)
            INSERT INTO prepared_queue(card_id,kind,active,reserved)
            SELECT printf('extra%05d',i),CASE WHEN i%2=0 THEN 'opening' ELSE 'tactic' END,(i%4<2),0 FROM n;")?;
        let after = observe()?;
        eprintln!(
            "Apply preparation SQLite VM steps: {before} before, {after} after 20,000 unrelated rows"
        );
        assert!(after <= before + 10);
        Ok(())
    }
}
