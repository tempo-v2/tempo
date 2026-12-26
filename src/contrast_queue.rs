//! Queue merges indexed comparison priority updates at ordinary card boundaries.
//! The single active exercise and immediate work always take precedence.
use crate::{contrast_learning as learning, daily_store, opening_retry, queue, queue_projection};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension};

fn slot(db: &Connection, id: &str, tier: i64, evidence: &str) -> Result<(i64, String)> {
    Ok(match learning::active(db, id, evidence)? {
        Some(s) if s.graduated() => (3, String::new()),
        Some(s) if s.retry() => (0, String::new()),
        Some(s) => (1, s.due),
        None if tier < 4 => (2, String::new()),
        None => (3, String::new()),
    })
}

pub(crate) fn stage(
    db: &Connection,
    generation: i64,
    id: &str,
    rank: i64,
    tier: i64,
    evidence: &str,
) -> Result<()> {
    let (kind, due) = slot(db, id, tier, evidence)?;
    db.execute(
        "INSERT INTO contrast_slot VALUES(?1,?2,?3,?4,?5)",
        (generation, id, rank, kind, due),
    )?;
    Ok(())
}

pub(crate) struct Offer {
    pub id: String,
    new: bool,
    day: String,
}

// Only the background preparer evaluates spacing, evidence and quotas.
pub(crate) fn prepare(db: &Connection, now: i64) -> Result<()> {
    let clock = opening_retry::completion_basis(db)?;
    let today = daily_store::day_at(now)?;
    // Conservative recovery cannot introduce a sixth new pair after losing
    // the daily counter. Due reviews remain eligible.
    db.execute(
        "INSERT OR IGNORE INTO contrast_pace VALUES(1,?1,?2,5)",
        (clock, &today),
    )?;
    if let Some(id) = db
        .query_row("SELECT id FROM contrast_dirty LIMIT 1", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
    {
        refresh(db, &id)?;
        db.execute("DELETE FROM contrast_dirty WHERE id=?1", [id])?;
    }
    let (last, day, count): (i64, String, i64) = db.query_row(
        "SELECT last_offer,day,introduced FROM contrast_pace WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if clock - last < 10 {
        return Ok(());
    }
    let recent = opening_retry::recent(db)?;
    let mut candidates = db.prepare_cached(
        "SELECT s.id FROM contrast_head h
        CROSS JOIN contrast_slot s INDEXED BY contrast_ready
        WHERE h.singleton=1 AND s.generation=h.generation AND s.kind=?1 AND s.due<=?2
          AND (?1<>2 OR h.day=?2)
        ORDER BY s.due,s.rank LIMIT 8",
    )?;
    for kind in 0..=2 {
        if kind == 2 && today == day && count >= 5 {
            break;
        }
        let mut rows = candidates.query((kind, &today))?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            if kind == 0 && !learning::read(db, &id)?.is_some_and(|s| s.spaced(&recent)) {
                continue;
            }
            db.execute("INSERT INTO contrast_offer SELECT 1,generation,?1,?2,?3 FROM contrast_head WHERE singleton=1
                ON CONFLICT(singleton) DO UPDATE SET generation=excluded.generation,id=excluded.id,day=excluded.day,
                    is_new=excluded.is_new
                WHERE generation!=excluded.generation OR id!=excluded.id OR day!=excluded.day
                   OR is_new!=excluded.is_new",
                (&id,&today,kind==2))?;
            return Ok(());
        }
    }
    Ok(())
}

pub(crate) fn prepared(db: &Connection, now: i64) -> Result<Option<Offer>> {
    let today = daily_store::day_at(now)?;
    let offer = db
        .query_row(
            "SELECT o.id,o.is_new,o.day FROM contrast_offer o
        JOIN contrast_head h ON h.singleton=o.singleton AND h.generation=o.generation
        WHERE o.singleton=1 AND o.day=?1 AND (o.is_new=0 OR h.day=?1)
          AND NOT EXISTS(SELECT 1 FROM contrast_dirty)",
            [&today],
            |r| {
                Ok(Offer {
                    id: r.get(0)?,
                    new: r.get(1)?,
                    day: r.get(2)?,
                })
            },
        )
        .optional()?;
    if offer.is_none() {
        return Ok(None);
    }
    if !queue_projection::prepared(db)?
        || daily_store::focus::active_request(db, &today)?.is_some()
        || db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_issued) OR EXISTS(SELECT 1 FROM queue_opening_pass)",
            [],
            |r| r.get::<_, bool>(0),
        )?
        || daily_store::order::head(db, &today)?
            .is_some_and(|e| queue::is_immediate_priority(e.pending_after))
    {
        return Ok(None);
    }
    Ok(offer)
}

pub(crate) fn lease(db: &Connection, offer: Offer) -> Result<()> {
    let clock = opening_retry::completion_basis(db)?;
    ensure!(
        db.execute(
            "DELETE FROM contrast_offer WHERE singleton=1 AND id=?1",
            [&offer.id]
        )? == 1
    );
    ensure!(
        db.execute(
            "UPDATE contrast_pace SET last_offer=?1,day=?2,
        introduced=CASE WHEN day=?2 THEN introduced ELSE 0 END+?3
        WHERE singleton=1",
            (clock, offer.day, offer.new)
        )? == 1
    );
    Ok(())
}

pub(crate) fn invalidate(db: &Connection, id: &str) -> Result<()> {
    db.execute("INSERT OR IGNORE INTO contrast_dirty VALUES(?1)", [id])?;
    Ok(())
}

fn refresh(db: &Connection, id: &str) -> Result<()> {
    // Cover publication racing the grade. Publication re-reads Learning when
    // staging rows, including rows not yet present at acceptance.
    let mut generations = db.prepare(
        "SELECT generation FROM contrast_slot WHERE id=?1 ORDER BY generation DESC LIMIT 2",
    )?;
    for generation in generations.query_map([id], |r| r.get::<_, i64>(0))? {
        let generation = generation?;
        if let Some((tier, evidence)) = db
            .query_row(
                "SELECT tier,evidence FROM contrast_pair WHERE generation=?1 AND id=?2",
                (generation, id),
                |r| Ok((r.get(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            let (kind, due) = slot(db, id, tier, &evidence)?;
            db.execute(
                "UPDATE contrast_slot SET kind=?3,due=?4 WHERE generation=?1 AND id=?2",
                (generation, id, kind, due),
            )?;
        }
    }
    Ok(())
}
