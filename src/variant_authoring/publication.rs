//! Stage local variant deltas without changing the visible revision. The next
//! accepted edit to the variant can reclaim a stopped or superseded attempt.
use super::*;
use crate::writer::Writer;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

enum Step {
    Claim,
    Reset(String),
    Line(String, usize, usize),
    Remove(String, usize),
    Publish(String),
    Done(serde_json::Value),
}

struct PreparedLine {
    id: String,
    route: String,
    start_at: usize,
    replaces: bool,
    positions: Vec<String>,
}
pub(super) struct Batch {
    edit: Edit,
    draft: String,
    address: Address,
    lines: Vec<PreparedLine>,
}

impl Batch {
    pub(super) fn new(
        mut edit: Edit,
        draft: String,
        address: Address,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let incoming = match &mut edit.mutation {
            Mutation::WriteVariant(lines) => std::mem::take(lines),
            Mutation::ArchiveVariant(ids) if !ids.is_empty() => {
                return Ok(Self {
                    edit,
                    draft,
                    address,
                    lines: Vec::new(),
                });
            }
            _ => return Err(catalog::Stale.into()),
        };
        let mut lines = Vec::new();
        for line in incoming {
            ensure!(!stopped(), Unavailable);
            let route = serde_json::to_string(&line.route)?;
            lines.push(PreparedLine {
                id: opening_variants::variant_line_id(&line, &route),
                route,
                start_at: line.start_at,
                replaces: line.replaces,
                positions: opening_variants::local_reply_addresses(&line, &edit.color)?
                    .into_iter()
                    .collect(),
            });
        }
        ensure!(!lines.is_empty(), catalog::Stale);
        Ok(Self {
            edit,
            draft,
            address,
            lines,
        })
    }

    fn turn(&self, db: &mut Connection, step: Step) -> Result<Step> {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before = tx.total_changes();
        let e = &self.edit;
        let v = &e.variant;
        if let Some(prior) = check_save(&tx, e, &self.draft)? {
            return Ok(Step::Done(prior));
        }
        if let Step::Reset(t) | Step::Line(t, ..) | Step::Publish(t) | Step::Remove(t, _) = &step {
            ensure!(
                tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM opening_variant WHERE id=?1 AND staging_token=?2)",
                    (v, t),
                    |r| r.get::<_, bool>(0)
                )?,
                catalog::Stale
            );
        }
        let next = match step {
            Step::Claim => {
                let token=tx.query_row("UPDATE opening_variant SET staging_token=hex(randomblob(16)) WHERE id=?1 RETURNING staging_token",[v],|r|r.get(0))?;
                Step::Reset(token)
            }
            Step::Reset(t) => {
                // Discard hidden position references first. Each statement
                // touches only this variant, using its epoch index.
                let refs=tx.execute("DELETE FROM opening_variant_position WHERE (variant,position,line) IN (
                    SELECT variant,position,line FROM opening_variant_position
                    WHERE variant=?1 AND first_epoch>(SELECT published_epoch FROM opening_variant WHERE id=?1) LIMIT 32)",[v])?;
                let withdrawn=tx.execute("UPDATE opening_variant_position SET last_epoch=NULL WHERE (variant,position,line) IN (
                    SELECT variant,position,line FROM opening_variant_position WHERE variant=?1
                    AND last_epoch>(SELECT published_epoch FROM opening_variant WHERE id=?1) LIMIT 24)",[v])?;
                let removals=tx.execute("UPDATE opening_variant_line SET last_epoch=NULL WHERE variant=?1 AND id IN (
                    SELECT id FROM opening_variant_line WHERE variant=?1
                    AND last_epoch>(SELECT published_epoch FROM opening_variant WHERE id=?1) LIMIT 32)",[v])?;
                let count=tx.execute("UPDATE opening_variant_line SET archived=1 WHERE variant=?1 AND id IN (
                    SELECT id FROM opening_variant_line WHERE variant=?1 AND archived=0
                    AND first_epoch>(SELECT published_epoch FROM opening_variant WHERE id=?1) LIMIT 32)",[v])?;
                if count == 32 || refs == 32 || removals == 32 || withdrawn == 24 {
                    Step::Reset(t)
                } else if self.lines.is_empty() {
                    Step::Remove(t, 0)
                } else {
                    Step::Line(t, 0, 0)
                }
            }
            Step::Remove(t, start) => {
                let Mutation::ArchiveVariant(ids) = &e.mutation else {
                    unreachable!()
                };
                let id = &ids[start];
                let n=tx.execute("UPDATE opening_variant_position SET last_epoch=(SELECT published_epoch+1 FROM opening_variant WHERE id=?1)
                    WHERE (variant,position,line) IN (SELECT variant,position,line FROM opening_variant_position
                        WHERE variant=?1 AND line=?2 AND last_epoch IS NULL LIMIT 96)",(v,id))?;
                if n == 96 {
                    Step::Remove(t, start)
                } else {
                    ensure!(tx.execute("UPDATE opening_variant_line SET last_epoch=(SELECT published_epoch+1 FROM opening_variant WHERE id=?1)
                        WHERE variant=?1 AND id=?2 AND archived=0 AND last_epoch IS NULL",(v,id))?==1,catalog::Stale);
                    if start + 1 < ids.len() {
                        Step::Remove(t, start + 1)
                    } else {
                        Step::Publish(t)
                    }
                }
            }
            Step::Line(t, i, offset) => {
                let line = &self.lines[i];
                if offset == 0 {
                    tx.execute("INSERT INTO opening_variant_line(variant,id,route,start_at,replaces,first_epoch)
                        VALUES(?1,?2,?3,?4,?5,(SELECT published_epoch+1 FROM opening_variant WHERE id=?1))
                        ON CONFLICT(variant,id) DO UPDATE SET archived=0,first_epoch=excluded.first_epoch,last_epoch=NULL WHERE archived=1 OR last_epoch<excluded.first_epoch",
                        (v,&line.id,&line.route,line.start_at,line.replaces))?;
                }
                let end = line.positions.len().min(offset + 96);
                let mut insert=tx.prepare_cached("INSERT INTO opening_variant_position(variant,position,line,first_epoch)
                    SELECT ?1,?2,?3,published_epoch+1 FROM opening_variant WHERE id=?1
                    ON CONFLICT(variant,position,line) DO UPDATE SET first_epoch=excluded.first_epoch,last_epoch=NULL WHERE last_epoch IS NOT NULL")?;
                for position in &line.positions[offset..end] {
                    insert.execute((v, position, &line.id))?;
                }
                if end < line.positions.len() {
                    Step::Line(t, i, end)
                } else if i + 1 < self.lines.len() {
                    Step::Line(t, i + 1, 0)
                } else {
                    Step::Publish(t)
                }
            }
            Step::Publish(t) => {
                ensure!(tx.execute("UPDATE opening_variant SET published_epoch=published_epoch+1,staging_token=NULL,revision=revision+1 WHERE id=?1 AND staging_token=?2",(v,t))?==1,catalog::Stale);
                Step::Done(record_save(&tx, e, &self.draft, &self.address)?)
            }
            Step::Done(_) => unreachable!(),
        };
        catalog::check_opening_write_budget(&tx, before)?;
        tx.commit()?;
        Ok(next)
    }
}

pub(super) async fn publish(writer: Writer, batch: Batch) -> Result<serde_json::Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let batch = Arc::new(batch);
    let mut step = Step::Claim;
    loop {
        let work = batch.clone();
        step = writer
            .foreground_until(deadline, move |db| work.turn(db, step))
            .await?;
        if let Step::Done(receipt) = step {
            return Ok(receipt);
        }
    }
}
