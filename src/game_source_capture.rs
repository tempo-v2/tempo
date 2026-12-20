//! Bounded Queue-owned capture of source-focused Games candidates. The day and
//! cutoff are supplied by the planner; no Games or Study state is consulted.
use anyhow::{ensure, Result};
use chrono::{Days, NaiveDate};
use rusqlite::{Connection, OptionalExtension};
use std::time::Instant;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Candidate {
    pub card: String,
    pub availability: i64,
    pub schedule: i64,
    pub due: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Capture {
    pub candidates: Vec<Candidate>,
    pub next_due: Option<i64>,
}

/// Capture the global earliest due and first unseen candidate. At most one
/// indexed row is read per date and lane; the hold-expiry probe is likewise
/// bounded to 90 date seeks. A deadline or stale hold returns Preparing, never
/// a partial list presented as complete.
pub(crate) fn capture(db: &Connection, day: &str, now: i64, deadline: Instant) -> Result<Capture> {
    let last = NaiveDate::parse_from_str(day, "%Y-%m-%d")?;
    let first = last.checked_sub_days(Days::new(89)).ok_or(crate::daily_store::Preparing)?;
    let mut expiry = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM prepared_queue INDEXED BY prepared_game_hold_expiry
         WHERE tactic_source='games' AND game_played_day=?1 AND tactic_hold_until<=?2)")?;
    let mut due_query = db.prepare_cached(
        "SELECT card_id,availability_version,schedule_version,due_at FROM prepared_queue INDEXED BY prepared_game_backlog
         WHERE tactic_source='games' AND active=1 AND reserved=0 AND tactic_hold_until IS NULL
           AND game_played_day=?1 AND due_at<=?2 ORDER BY due_at,card_id LIMIT 1")?;
    let mut unseen_query = db.prepare_cached(
        "SELECT card_id,availability_version,schedule_version FROM prepared_queue INDEXED BY prepared_game_backlog
         WHERE tactic_source='games' AND active=1 AND reserved=0 AND tactic_hold_until IS NULL
           AND game_played_day=?1 AND due_at IS NULL ORDER BY due_at,card_id LIMIT 1")?;
    let mut future_query = db.prepare_cached(
        "SELECT due_at FROM prepared_queue INDEXED BY prepared_game_backlog
         WHERE tactic_source='games' AND active=1 AND reserved=0 AND tactic_hold_until IS NULL
           AND game_played_day=?1 AND due_at>?2 ORDER BY due_at,card_id LIMIT 1")?;
    let mut best_due: Option<(i64, Candidate)> = None;
    let mut best_unseen: Option<Candidate> = None;
    let mut next_due: Option<i64> = None;
    for offset in 0..90 {
        ensure!(Instant::now() < deadline, crate::daily_store::Preparing);
        let date = first.checked_add_days(Days::new(offset)).ok_or(crate::daily_store::Preparing)?.to_string();
        ensure!(!expiry.query_row((&date, day), |row| row.get::<_, bool>(0))?, crate::daily_store::Preparing);
        let due = due_query.query_row((&date,now), |row| Ok((row.get::<_,String>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,row.get::<_,i64>(3)?))).optional()?;
        if let Some((card,availability,schedule,due_at)) = due {
            let item = Candidate { card, availability, schedule, due:true };
            if best_due.as_ref().is_none_or(|(prior, old)| (due_at,&item.card)<(*prior,&old.card)) { best_due=Some((due_at,item)); }
        }
        let unseen = unseen_query.query_row([&date], |row| Ok(Candidate {
            card:row.get(0)?,availability:row.get(1)?,schedule:row.get(2)?,due:false,
        })).optional()?;
        if let Some(item)=unseen && best_unseen.as_ref().is_none_or(|old| item.card<old.card) { best_unseen=Some(item); }
        if let Some(future) = future_query.query_row((&date,now), |row| row.get::<_,i64>(0)).optional()? {
            next_due = Some(next_due.map_or(future, |old| old.min(future)));
        }
    }
    ensure!(Instant::now() < deadline, crate::daily_store::Preparing);
    Ok(Capture { candidates: best_due.into_iter().map(|(_,item)|item).chain(best_unseen).collect(), next_due })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn captures_only_ready_ninety_day_games_in_due_then_unseen_order() -> Result<()> {
        let db=Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE prepared_queue(card_id TEXT PRIMARY KEY, availability_version INTEGER, schedule_version INTEGER, active INTEGER, reserved INTEGER, tactic_source TEXT, tactic_hold_until TEXT, game_played_day TEXT, due_at INTEGER);
            CREATE INDEX prepared_game_backlog ON prepared_queue(game_played_day,due_at,card_id) WHERE active=1 AND reserved=0 AND tactic_source='games' AND tactic_hold_until IS NULL;
            CREATE INDEX prepared_game_hold_expiry ON prepared_queue(game_played_day,tactic_hold_until) WHERE tactic_source='games' AND tactic_hold_until IS NOT NULL;
            INSERT INTO prepared_queue VALUES
             ('early',1,1,1,0,'games',NULL,'2026-12-19',10),('later',1,1,1,0,'games',NULL,'2026-12-20',20),
             ('new',2,3,1,0,'games',NULL,'2026-12-20',NULL),('future',4,5,1,0,'games',NULL,'2026-12-20',150),('old',1,1,1,0,'games',NULL,'2026-09-20',1),
             ('held',1,1,1,0,'games','2027-01-01','2026-12-20',1),('captured',1,1,1,0,'captured',NULL,'2026-12-20',1);")?;
        let result=capture(&db,"2026-12-20",100,Instant::now()+Duration::from_secs(1))?;
        assert_eq!(result.candidates.iter().map(|c|c.card.as_str()).collect::<Vec<_>>(),vec!["early","new"]);
        assert!(result.candidates[0].due && !result.candidates[1].due);
        assert_eq!(result.next_due, Some(150));
        let after = capture(&db,"2026-12-20",150,Instant::now()+Duration::from_secs(1))?;
        assert_eq!(after.next_due, None);
        db.execute("DELETE FROM prepared_queue WHERE card_id IN ('early','later')",[])?;
        let crossed = capture(&db,"2026-12-20",150,Instant::now()+Duration::from_secs(1))?;
        assert_eq!(crossed.candidates[0].card, "future");
        assert!(capture(&db,"2026-12-20",100,Instant::now()).is_err());
        db.execute("UPDATE prepared_queue SET tactic_hold_until='2026-12-20' WHERE card_id='held'",[])?;
        assert!(capture(&db,"2026-12-20",100,Instant::now()+Duration::from_secs(1)).is_err());
        Ok(())
    }
}
