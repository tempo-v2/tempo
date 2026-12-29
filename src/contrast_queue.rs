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

fn stage(
    db: &Connection,
    generation: i64,
    id: &str,
    rank: i64,
    tier: i64,
    evidence: &str,
) -> Result<()> {
    let (kind, due) = slot(db, id, tier, evidence)?;
    db.execute(
        "INSERT INTO contrast_slot(generation,id,rank,kind,due) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(generation,id) DO UPDATE SET kind=excluded.kind,due=excluded.due",
        (generation, id, rank, kind, due),
    )?;
    Ok(())
}

// The publication ranks are contiguous from one. The first indexed gap
// bounds the usable prefix even if a middle row disappeared after staging.
fn incomplete(db: &Connection) -> Result<Option<(i64, i64)>> {
    Ok(db
        .query_row(
            "SELECT h.generation, coalesce((
            SELECT max(rank) FROM contrast_slot INDEXED BY contrast_slot_rank
            WHERE generation=h.generation AND rank<coalesce((
                SELECT min(rank) FROM contrast_slot INDEXED BY contrast_slot_gap
                WHERE generation=h.generation AND gap_before=1
            ),9223372036854775807)
         ),0) AS prefix
         FROM contrast_head h WHERE h.singleton=1 AND prefix < (
            SELECT max(rank) FROM contrast_pair INDEXED BY contrast_order
            WHERE generation=h.generation
         )",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Project one page of the already published head in a separate writer turn.
/// The next call resumes the durable prefix or starts at the new head.
pub(crate) fn project(db: &Connection) -> Result<bool> {
    let Some((generation, mut after)) = incomplete(db)? else {
        return Ok(true);
    };
    db.execute(
        "DELETE FROM contrast_offer WHERE generation=?1",
        [generation],
    )?;
    let mut query = db.prepare_cached(
        "SELECT id,rank,tier,evidence FROM contrast_pair INDEXED BY contrast_order
         WHERE generation=?1 AND rank>?2
           AND rank<coalesce((SELECT min(rank) FROM contrast_slot INDEXED BY contrast_slot_rank
                              WHERE generation=?1 AND rank>?2),9223372036854775807)
         ORDER BY rank LIMIT 32",
    )?;
    let mut rows = query.query((generation, after))?;
    while let Some(row) = rows.next()? {
        let rank: i64 = row.get(1)?;
        ensure!(rank == after + 1, "Incomplete comparison publication");
        stage(
            db,
            generation,
            &row.get::<_, String>(0)?,
            rank,
            row.get(2)?,
            &row.get::<_, String>(3)?,
        )?;
        after = rank;
    }
    Ok(incomplete(db)?.is_none())
}

pub(crate) struct Offer {
    pub id: String,
    new: bool,
    day: String,
}

// Only the background preparer ranks candidates. Lease rechecks pace atomically.
pub(crate) fn prepare(db: &Connection, now: i64) -> Result<()> {
    if incomplete(db)?.is_some() {
        return Ok(());
    }
    let clock = opening_retry::completion_basis(db)?;
    let today = daily_store::day_at(now)?;
    // Conservative recovery cannot introduce a sixth new pair after losing
    // the daily counter. Due reviews remain eligible.
    if db.execute(
        "INSERT OR IGNORE INTO contrast_pace VALUES(1,?1,?2,5)",
        (clock, &today),
    )? == 1
    {
        db.execute("DELETE FROM contrast_offer WHERE singleton=1", [])?;
    }
    if let Some(id) = db
        .query_row("SELECT id FROM contrast_dirty LIMIT 1", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
    {
        // A manual miss can supersede a prepared offer before Daily leases it.
        db.execute(
            "DELETE FROM contrast_offer WHERE singleton=1 AND id=?1",
            [&id],
        )?;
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
    if offer.is_none() || incomplete(db)?.is_some() {
        return Ok(None);
    }
    if !queue_projection::prepared(db)?
        || daily_store::focus::active_request(db, &today)?.is_some()
        || db.query_row(
            // Opening passes outlive their lease for continuation. Only
            // issued work reserves the turn after Study checks for resume.
            "SELECT EXISTS(SELECT 1 FROM queue_issued)",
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
        WHERE singleton=1 AND ?1-last_offer>=10
          AND (?3=0 OR day<>?2 OR introduced<5)",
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
    // Future heads read current Learning when projected. An old assessment
    // addresses only the same version in the currently published head.
    let row = db
        .query_row(
            "SELECT p.generation,p.rank,p.tier,p.evidence FROM contrast_head h
         CROSS JOIN contrast_pair p ON p.generation=h.generation
         WHERE h.singleton=1 AND p.id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?)),
        )
        .optional()?;
    if let Some((generation, rank, tier, evidence)) = row {
        stage(db, generation, id, rank, tier, &evidence)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Database, queue_store};

    #[test]
    fn projection_resumes_and_repairs_missing_slots() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("projection.sqlite");
        let mut db = Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        let today = daily_store::day_at(now)?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        for i in 0..10 {
            opening_retry::completed(&db, &format!("other-{i}"))?;
        }
        db.execute("UPDATE contrast_head SET generation=1,day=?1", [&today])?;
        // The addressed projection must not hydrate any published board payload.
        db.execute_batch(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<65)
            INSERT INTO contrast_pair(generation,id,rank,tier,color,a,b,content,evidence)
            SELECT 1,'p'||i,i,2,'white','a'||i,'b'||i,'poison','' FROM seq;",
        )?;
        let page = |db: &Connection| -> Result<bool> {
            let tx = db.unchecked_transaction()?;
            let complete = project(&tx)?;
            tx.commit()?;
            Ok(complete)
        };
        assert!(!page(&db)?);
        assert_eq!(incomplete(&db)?, Some((1, 32)));
        prepare(&db, now)?;
        assert!(
            !db.query_row("SELECT EXISTS(SELECT 1 FROM contrast_offer)", [], |r| r
                .get::<_, bool>(0))?
        );
        drop(db);
        let db = Database::init(&path)?;
        assert!(!page(&db)?);
        assert_eq!(incomplete(&db)?, Some((1, 64)));
        assert!(page(&db)?);
        prepare(&db, now)?;
        assert_eq!(prepared(&db, now)?.unwrap().id, "p1");
        // Even a still-present offer is inadmissible after an interior deletion.
        db.execute("DELETE FROM contrast_slot WHERE rank BETWEEN 10 AND 12", [])?;
        assert_eq!(incomplete(&db)?, Some((1, 9)));
        assert!(prepared(&db, now)?.is_none());
        let writes = db.total_changes();
        assert!(page(&db)?);
        assert!(db.total_changes() - writes <= 5); // 3 rows, successor gap, old offer
        prepare(&db, now)?;
        assert_eq!(prepared(&db, now)?.unwrap().id, "p1");
        // A grade during projection survives slot loss and restart.
        db.execute("DELETE FROM contrast_slot WHERE rank=1", [])?;
        learning::assess(&db, "p1", "", true, &today, 10)?;
        invalidate(&db, "p1")?;
        assert!(prepared(&db, now)?.is_none());
        assert!(page(&db)?);
        prepare(&db, now)?;
        assert_eq!(prepared(&db, now)?.unwrap().id, "p2");
        assert_eq!(
            db.query_row("SELECT kind FROM contrast_slot WHERE id='p1'", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    }
}
