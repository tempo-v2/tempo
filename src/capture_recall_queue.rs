//! Queue's bounded, disposable projection of accepted recall obligations.
//! Callers supply authoritative values and validate availability, holds, and
//! publication version. This module never reads Study attempts or phases.
use anyhow::{ensure, Result};
use rusqlite::{Connection, OptionalExtension};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RecallOffer {
    pub card: String,
    pub generation: i64,
    pub version: String,
    pub after_completion: i64,
    pub required: u8,
    pub availability: i64,
    pub schedule: i64,
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RecallOffer> {
    Ok(RecallOffer { card:r.get(0)?, generation:r.get(1)?, version:r.get(2)?,
        after_completion:r.get(3)?, required:r.get(4)?, availability:r.get(5)?, schedule:r.get(6)? })
}

/// Project an addressed current Learning obligation in the caller's writer transaction.
pub(crate) fn upsert(db: &Connection, offer: &RecallOffer) -> Result<()> {
    ensure!(!offer.card.is_empty() && !offer.version.is_empty() && offer.generation > 0
        && offer.after_completion >= 0 && (3..=15).contains(&offer.required), "Invalid recall projection");
    db.execute("INSERT INTO queue_capture_recall(card,generation,version,after_completion,required,availability,schedule)
        VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(card) DO UPDATE SET
        generation=excluded.generation,version=excluded.version,after_completion=excluded.after_completion,
        required=excluded.required,availability=excluded.availability,schedule=excluded.schedule
        WHERE excluded.generation>=queue_capture_recall.generation",
        (&offer.card,offer.generation,&offer.version,offer.after_completion,offer.required,offer.availability,offer.schedule))?;
    Ok(())
}

/// Delete only the completed generation, preserving newer obligations.
pub(crate) fn delete(db: &Connection, card: &str, generation: i64) -> Result<bool> {
    Ok(db.execute("DELETE FROM queue_capture_recall WHERE card=?1 AND generation=?2", (card,generation))? == 1)
}

pub(crate) fn get(db: &Connection, card: &str) -> Result<Option<RecallOffer>> {
    Ok(db.query_row("SELECT card,generation,version,after_completion,required,availability,schedule FROM queue_capture_recall WHERE card=?1", [card], row).optional()?)
}

/// Bounded keyset page for one threshold; caller merges the 13 threshold ranges
/// and checks exact distinct-card evidence and current availability at issuance.
pub(crate) fn candidates(db: &Connection, required: u8, cutoff: i64, after: (i64,i64), limit: usize) -> Result<Vec<RecallOffer>> {
    ensure!((3..=15).contains(&required) && (1..=16).contains(&limit), "Invalid recall candidate page");
    let mut stmt = db.prepare_cached("SELECT card,generation,version,after_completion,required,availability,schedule
        FROM queue_capture_recall INDEXED BY queue_capture_recall_spacing
        WHERE required=?1 AND after_completion<?2 AND (after_completion,generation)>(?3,?4)
        ORDER BY after_completion,generation LIMIT ?5")?;
    let rows = stmt.query_map((required,cutoff,after.0,after.1,limit as i64), row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_pages_and_generation_fences() -> Result<()> {
        let db=Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE cards(id TEXT PRIMARY KEY) STRICT; INSERT INTO cards VALUES('a'),('b');")?;
        db.execute_batch(include_str!("capture_recall_queue.sql"))?;
        let a=RecallOffer { card:"a".into(),generation:1,version:"v1".into(),after_completion:5,required:3,availability:2,schedule:7 };
        upsert(&db,&a)?;
        let mut newer=a.clone(); newer.generation=3; newer.after_completion=10;
        upsert(&db,&newer)?; upsert(&db,&a)?;
        assert_eq!(get(&db,"a")?,Some(newer.clone()));
        assert!(!delete(&db,"a",1)?);
        let mut b=a.clone(); b.card="b".into(); b.generation=2; b.after_completion=6;
        upsert(&db,&b)?;
        assert_eq!(candidates(&db,3,11,(0,0),1)?,vec![b.clone()]);
        assert_eq!(candidates(&db,3,11,(6,2),16)?,vec![newer.clone()]);
        assert!(delete(&db,"a",3)?);
        Ok(())
    }
}
