//! Persisted daily membership. The serving reader only sees prepared work.

mod encounter_policy;
pub(crate) mod encounters;
pub(crate) mod add_new;
pub(crate) mod focus;
pub(crate) mod game_openings;
pub(crate) mod forecast;
pub(crate) mod opening_pass;
pub(crate) mod order;
mod priority;
pub(crate) mod rebuild;
use crate::{
    daily_forecast::{self, Request, Response, Score},
    daily_openings::{self, ForecastReply, OpeningProjectionExpired, Projection, Reply, SavedLine},
    daily_plan::{self, Candidate, Prerequisites, Selection},
    db::{self, Database},
    queue::Preparing,
    writer::Writer,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Days, Local, NaiveDate, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate, hooks::Action, params};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    future::{Future, poll_fn},
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context as PollContext, Poll, Waker},
    time::{Duration, Instant},
};

// Small lane changes may publish inline. Larger lanes stage and switch heads.
const INLINE_NEW_SLOTS: usize = 20;
const BATCH: usize = 64;
const ANSWER_UNLOCK_BATCH: usize = 12;
const WORKER_UNLOCK_BATCH: usize = 32;
const READ_BUDGET: Duration = Duration::from_secs(15);
const CAPTURE_BYTES: usize = 32 * 1024 * 1024;

const LANE_QUANTUM: Duration = Duration::from_millis(40);
const LANE_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[cfg(test)]
thread_local! {
    static SLOW_LANE_FIXTURE: RefCell<Option<(Lane, Arc<std::sync::atomic::AtomicUsize>)>> = const { RefCell::new(None) };
    static DUE_CAPTURE_FIXTURE: RefCell<Option<Arc<std::sync::atomic::AtomicUsize>>> = const { RefCell::new(None) };
    static SLOW_FOCUS_FIXTURE: RefCell<Option<(Instant, Arc<std::sync::atomic::AtomicUsize>)>> = const { RefCell::new(None) };
    static LATE_FOCUS_FIXTURE: RefCell<Option<LateFocusFixture>> = const { RefCell::new(None) };
}

#[cfg(test)]
async fn delay_focus_capture_for_test(quantum: &Quantum) {
    if let Some((release, steps)) = SLOW_FOCUS_FIXTURE.with(|fixture| fixture.borrow().clone()) {
        while Instant::now() < release {
            std::thread::sleep(Duration::from_millis(10));
            steps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            quantum.checkpoint().await;
        }
    }
}

#[cfg(test)]
#[derive(Clone)]
enum LateFocusFixture {
    Slow(Instant, Arc<std::sync::atomic::AtomicUsize>),
    Grouped(Instant, Arc<std::sync::atomic::AtomicUsize>),
    Interrupt(Arc<std::sync::atomic::AtomicUsize>),
}

#[cfg(test)]
async fn later_focus_capture_for_test(db: &Connection, quantum: &Quantum) {
    let fixture = LATE_FOCUS_FIXTURE.with(|fixture| fixture.borrow().clone());
    match fixture {
        Some(LateFocusFixture::Slow(release, steps)) => {
            while Instant::now() < release {
                std::thread::sleep(Duration::from_millis(10));
                steps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                quantum.checkpoint().await;
            }
        }
        Some(LateFocusFixture::Interrupt(steps)) => {
            db.progress_handler(1, Some(move || {
                steps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            }));
        }
        Some(LateFocusFixture::Grouped(..)) | None => {}
    }
}

#[cfg(test)]
async fn delay_grouped_focus_for_test(quantum: &Quantum) {
    let fixture = LATE_FOCUS_FIXTURE.with(|fixture| fixture.borrow().clone());
    if let Some(LateFocusFixture::Grouped(release, steps)) = fixture {
        while Instant::now() < release {
            std::thread::sleep(Duration::from_millis(10));
            steps.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            quantum.checkpoint().await;
        }
    }
}

/// A lane yields only at explicit checkpoints. The same thread resumes it
/// after visiting the other lanes. No database callback runs another lane.
#[derive(Default)]
struct Quantum {
    end: Cell<Option<Instant>>,
    sql_end: Arc<Mutex<Option<Instant>>>,
    empty_order_retry: Cell<Option<order::EmptyOrderRetry>>,
    opening_retry_scan: RefCell<Option<order::OpeningRetryScan>>,
    correction_cursor: Cell<game_openings::correction_count::Cursor>,
    tactic_build: RefCell<Option<TacticBuild>>,
    tactic_add_build: RefCell<Option<TacticBuild>>,
    opening_add_build: RefCell<Option<priority::Addition>>,
    idle_reader: RefCell<Option<Connection>>,
    game_scan: RefCell<Option<game_openings::ScanContinuation>>,
    game_prefixes: game_openings::PrefixCache,
    correction_prefixes: game_openings::PrefixCache,
    #[cfg(test)]
    delayed: Cell<bool>,
}

impl Quantum {
    fn start(&self, _lane: Lane) {
        #[cfg(test)]
        self.delayed.set(SLOW_LANE_FIXTURE.with(|fixture| {
            fixture.borrow().as_ref().is_some_and(|(lane, _)| *lane == _lane)
        }));
        let end = Some(Instant::now() + LANE_QUANTUM);
        self.end.set(end);
        *self.sql_end.lock().unwrap() = end;
    }

    fn expired(&self) -> bool {
        self.end.get().is_some_and(|end| Instant::now() >= end)
    }

    fn limit_sql(
        &self,
        db: &Connection,
        deadline: Instant,
        stop: Option<&tokio::sync::watch::Receiver<bool>>,
    ) {
        let sql_end = self.sql_end.clone();
        let stop = stop.cloned();
        db.progress_handler(
            1000,
            Some(move || {
                let now = Instant::now();
                now >= deadline
                    || stop.as_ref().is_some_and(|stop| *stop.borrow())
                    || sql_end.lock().unwrap().is_some_and(|end| now >= end)
            }),
        );
    }

    async fn checkpoint(&self) {
        #[cfg(test)]
        if self.delayed.get()
            && let Some((_, steps)) = SLOW_LANE_FIXTURE.with(|fixture| fixture.borrow().clone())
        {
            use std::sync::atomic::Ordering::SeqCst;
            while steps.load(SeqCst) < 150 {
                std::thread::sleep(Duration::from_millis(10));
                steps.fetch_add(1, SeqCst);
                self.yield_if_expired().await;
            }
        }

        self.yield_if_expired().await;
    }

    async fn yield_if_expired(&self) {
        if self.expired() {
            let mut yielded = false;
            poll_fn(|_| {
                if yielded {
                    Poll::Ready(())
                } else {
                    yielded = true;
                    Poll::Pending
                }
            })
            .await;
        }
    }

}

pub(crate) fn tactic_holds_need_release(db: &Connection, day: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM prepared_queue
         INDEXED BY prepared_tactic_backlog_expiry WHERE tactic_hold_until<=?1)",
        [day],
        |row| row.get(0),
    )?)
}

/// The day worker refreshes only the Queue projection, in bounded writes.
/// Expiry and its trigger effects must roll back if the revision cannot advance.
pub(crate) fn release_tactic_holds(db: &mut Connection, day: &str) -> Result<()> {
    // Each release can update the hold, insert pending work, reserve the card,
    // invalidate order and change the candidate up to three times under either
    // trigger order. Reserve two more writes for the clock and its order fence.
    const BATCH_LIMIT: usize = (128 - 2) / 7;
    let tx = db.transaction_with_behavior(Immediate)?;
    let before = tx.total_changes();
    let released = tx.execute(
        "UPDATE prepared_queue SET tactic_hold_until=NULL WHERE card_id IN (
            SELECT card_id FROM prepared_queue INDEXED BY prepared_tactic_backlog_expiry
            WHERE tactic_hold_until<=?1 ORDER BY tactic_hold_until,card_id LIMIT ?2
        )",
        (day, BATCH_LIMIT),
    )?;
    if released != 0 {
        // daily_clock has a single key constrained to 1 by daily_queue.sql.
        let revised = tx.execute(
            "UPDATE daily_clock SET personal_tactics=personal_tactics+1",
            [],
        )?;
        ensure!(revised == 1, "Missing daily Queue revision");
    }
    ensure!(tx.total_changes() - before <= 128, "Tactic expiry exceeded the writer budget");
    tx.commit()?;
    Ok(())
}

pub(crate) fn day_at(now: i64) -> Result<String> {
    Ok(DateTime::from_timestamp(now, 0)
        .context("Invalid Study clock")?
        .with_timezone(&Local)
        .date_naive()
        .to_string())
}

/// Read-only Queue publication fact for optional application orchestration.
pub(crate) fn order_published_for_day(db: &Connection, day: &str) -> Result<bool> {
    Ok(order::published_order(db, day)?.is_some_and(|order| !order.empty || order.complete))
}

// Today and the preceding 89 calendar days in the Study time zone.
const GAME_PUZZLE_DAYS: u64 = 90;

pub(crate) fn game_puzzle_start(day: &str) -> Result<String> {
    Ok(day
        .parse::<NaiveDate>()?
        .checked_sub_days(Days::new(GAME_PUZZLE_DAYS - 1))
        .context("Invalid game puzzle window")?
        .to_string())
}

#[derive(Clone)]
struct Day {
    key: String,
    cutoff: i64,
    high_water: i64,
    opening_limit: usize,
    tactic_limit: usize,
    mode: String,
    due_head: Option<i64>,
    due_coverage: Option<i64>,
    openings: Option<i64>,
    tactics: Option<i64>,
    source: String,
    fresh: bool,
    commitments: i64,
    mix_balance: i64,
    opening_head: i64,
    tactic_head: i64,
    opening_paused: bool,
    intake_held: bool,
    tactic_first_grades: i64,
}

impl Day {
    fn openings_ready(&self, clock: &Clock) -> bool {
        self.openings == Some(clock.openings)
    }

    fn new_tactics_enabled(&self, db: &Connection) -> Result<bool> {
        Ok(self.tactic_limit != 0 && !tactics_paused(db)?)
    }

    fn head(&self, kind: &str) -> i64 {
        if kind == "opening" {
            self.opening_head
        } else {
            self.tactic_head
        }
    }
}

fn day(db: &Connection, key: &str) -> Result<Option<Day>> {
    Ok(db
        .prepare_cached(
            "SELECT cutoff,high_water,daily_day.opening_limit+opening_extra,daily_day.tactic_limit+tactic_extra,
                mode,due_head,due_coverage,openings_version,tactics_version,opening_order,
                fresh_order,commitments,mix_balance,opening_new_head,tactic_new_head,paused,tactic_first_grades,
                intake_state<>'regular'
         FROM daily_day CROSS JOIN new_opening_settings WHERE day=?1",
        )?
        .query_row(
            [key],
            |r| {
                Ok(Day {
                    key: key.to_owned(),
                    cutoff: r.get(0)?,
                    high_water: r.get(1)?,
                    opening_limit: r.get(2)?,
                    tactic_limit: r.get(3)?,
                    mode: r.get(4)?,
                    due_head: r.get(5)?,
                    due_coverage: r.get(6)?,
                    openings: r.get(7)?,
                    tactics: r.get(8)?,
                    source: r.get(9)?,
                    fresh: r.get(10)?,
                    commitments: r.get(11)?,
                    mix_balance: r.get(12)?,
                    opening_head: r.get(13)?,
                    tactic_head: r.get(14)?,
                    opening_paused: r.get(15)?,
                    tactic_first_grades: r.get(16)?,
                    intake_held: r.get(17)?,
                })
            },
        )
        .optional()?)
}

struct Clock {
    openings: i64,
    priority: i64,
    sequence: i64,
    authoring: i64,
    tactics: i64,
    coverage: i64,
    last_order: Option<String>,
    current_day: Option<String>,
}
fn clock(db: &Connection) -> Result<Clock> {
    Ok(db.prepare_cached(
        "SELECT openings,tactics,coverage,last_order_day,current_day,authoring,priority,sequence FROM daily_clock",
    )?.query_row(
        [],
        |r| {
            Ok(Clock {
                openings: r.get(0)?,
                priority: r.get(6)?,
                sequence: r.get(7)?,
                tactics: r.get(1)?,
                coverage: r.get(2)?,
                last_order: r.get(3)?,
                current_day: r.get(4)?,
                authoring: r.get(5)?,
            })
        },
    )?)
}

fn open_day(db: &mut Connection, key: &str, now: i64) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    claim_day(&tx, key, now)?;
    tx.commit()?;
    Ok(())
}

fn claim_day(tx: &Connection, key: &str, now: i64) -> Result<()> {
    let added = tx.execute(
        "WITH intake AS (
           SELECT c.sequence,s.opening_limit,s.tactic_limit,s.ordering,c.cutover_day IS ?1 AS held
           FROM daily_clock c CROSS JOIN new_opening_settings s
         )
         INSERT OR IGNORE INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode,intake_state)
         SELECT ?1,?2,sequence,CASE WHEN held THEN 0 ELSE opening_limit END,
           CASE WHEN held THEN 0 ELSE tactic_limit END,ordering,
           CASE WHEN held THEN 'cutover_hold' ELSE 'regular' END
         FROM intake",
        (key, now),
    )?;
    if added != 0 {
        // An issued or released introduction retains its charge across midnight.
        tx.execute(
            "INSERT INTO daily_new(day,card_id,kind,ordinal,availability_version,parents,waiting,committed)
          SELECT ?1,p.card_id,p.kind,row_number() OVER (ORDER BY p.kind,p.card_id),p.availability_version,'[]',0,1
          FROM (SELECT card_id,kind,availability_version
                FROM prepared_queue INDEXED BY prepared_reserved_regular_new
                WHERE active=1 AND reserved=1 AND due_at IS NULL AND tactic_source IS NULL
                  AND NOT (EXISTS(SELECT 1 FROM queue_issued i CROSS JOIN opening_game_lease g ON g.work=i.work
                      WHERE i.card_id=prepared_queue.card_id AND g.introduction=1)
                    AND NOT EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=prepared_queue.card_id))
                  AND (kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=prepared_queue.card_id))
                ORDER BY kind,card_id LIMIT 21) p",
            [key],
        )?;
    }
    tx.execute(
        "UPDATE daily_clock SET current_day=?1 WHERE current_day IS NOT ?1",
        [key],
    )?;
    Ok(())
}

fn taking_new(db: &Connection) -> Result<bool> {
    Ok(
        db.query_row("SELECT NOT paused FROM new_opening_settings", [], |r| {
            r.get(0)
        })?,
    )
}

fn tactics_paused(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT tactics_paused FROM new_opening_settings",
        [],
        |row| row.get(0),
    )?)
}

struct ReadyWork {
    openings: bool,
    tactics: bool,
    openings_pending: bool,
    tactics_pending: bool,
    reviews: i64,
    introductions: i64,
}

fn ready_work(db: &Connection, day: &Day) -> Result<ReadyWork> {
    let clock = clock(db)?;
    let openings_enabled = day.opening_limit != 0 && taking_new(db)?;
    let opening_ready = day.openings_ready(&clock)
        && (!openings_enabled || pending_unlock(db, day.opening_head)?.is_none());
    let tactic_ready = day.tactics == Some(clock.tactics);
    let openings = openings_enabled && opening_ready;
    let tactics_enabled = day.new_tactics_enabled(db)?;
    let tactics = tactics_enabled && tactic_ready;
    let reviews: i64 = db
        .prepare_cached("SELECT remaining FROM daily_due_size WHERE day=?1 AND generation=?2")?
        .query_row((&day.key, day.due_head), |r| r.get(0))
        .optional()?
        .unwrap_or(0);
    let size = |kind| lane_size(db, day, kind).map(|(_, ready)| ready);
    Ok(ReadyWork {
        openings,
        tactics,
        openings_pending: !opening_ready
            && (openings_enabled || has_unseen_opening_commitment(db)?),
        tactics_pending: tactics_enabled && !tactic_ready,
        reviews,
        introductions: if openings { size("opening")? } else { 0 }
            + if tactics { size("tactic")? } else { 0 },
    })
}

/// Compute the actual mix effect for an eligible retained ordinary member
/// outside the current prepared order. Read only maintained lane counters.
pub(crate) fn continuation_balance(db: &Connection, key: &str, introduction: bool) -> Result<Option<i64>> {
    let Some(day) = day(db, key)? else { return Ok(None) };
    // The general planner may inspect retained unseen commitments when the
    // opening projection is stale. Mix accounting needs only current counts.
    let clock = clock(db)?;
    if !day.openings_ready(&clock) || day.due_coverage != Some(clock.coverage) {
        return Ok(None);
    }
    let work = ready_work(db, &day)?;
    if day.due_head.is_none() || work.openings_pending || work.tactics_pending {
        return Ok(None);
    }
    Ok(Some(daily_plan::opening_pass_balance(
        day.mix_balance, work.reviews, work.introductions, introduction,
    )))
}

pub fn commit_slot(db: &Connection, card: &str, now: i64) -> Result<()> {
    let day = day_at(now)?;
    // Day creation and carryover belong to the background planner. A first
    // Next after midnight never performs that batch work inside issuance.
    ensure!(
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM daily_day WHERE day=?1)",
            [&day],
            |r| r.get::<_, bool>(0),
        )?,
        Preparing
    );
    db.execute(
        "DELETE FROM daily_due WHERE card_id=?1 AND day=?2
         AND generation IN ((SELECT due_generation FROM daily_clock),
           (SELECT due_head FROM daily_day WHERE day=?2))",
        (card, &day),
    )?;
    if db.execute(
        "UPDATE daily_new SET committed=1,generation=0 WHERE card_id=?1 AND day=?2 AND committed=0
         AND generation IN (SELECT opening_new_head FROM daily_day WHERE day=?2
                             UNION ALL SELECT tactic_new_head FROM daily_day WHERE day=?2)
         AND kind=(SELECT kind FROM cards WHERE id=?1)",
        (card, &day),
    )? != 0
    {
        db.execute(
            "UPDATE daily_day SET commitments=commitments+1 WHERE day=?1",
            [&day],
        )?;
    }
    Ok(())
}

/// A new accepted opening result can only change today's selected dependency rows.
pub fn refresh_parent(db: &Connection, card: &str, now: i64) -> Result<()> {
    let opening: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM prepared_queue WHERE card_id=?1 AND kind='opening')",
        [card],
        |r| r.get(0),
    )?;
    if opening {
        crate::opening_priority::note_introduction(db, card)?;
        let day = day_at(now)?;
        if let Some(today) = self::day(db, &day)? {
            let mut needs_rebuild = false;
            if today.openings_ready(&clock(db)?) {
                if today.opening_head == 0 {
                    needs_rebuild = !refresh_regular_parent(db, &day, card)?;
                } else {
                    let generation = today.opening_head;
                    if unlock_children(db, &day, generation, card, ANSWER_UNLOCK_BATCH)? {
                        db.execute(
                            "INSERT OR IGNORE INTO daily_new_unlock VALUES(?1,?2)",
                            (generation, card),
                        )?;
                    }
                }
            }
            if needs_rebuild {
                db.execute(
                    "UPDATE daily_day SET commitments=commitments+1,openings_version=NULL WHERE day=?1",
                    [&day],
                )?;
            } else {
                db.execute(
                    "UPDATE daily_day SET commitments=commitments+1 WHERE day=?1",
                    [&day],
                )?;
            }
        }
    }
    Ok(())
}

/// Generation zero keeps the regular-size lane inline. Seek at most one more
/// row than that lane may publish, and read only bounded dependency payloads.
/// An oversized retained lane is rebuilt by the worker after acceptance.
fn refresh_regular_parent(db: &Connection, day: &str, parent: &str) -> Result<bool> {
    const MAX_PARENT_BYTES: usize = 4 * 1024;
    let limit = INLINE_NEW_SLOTS;
    let rows = {
        let mut query = db.prepare_cached(
            "SELECT card_id,waiting,CASE WHEN octet_length(parents)<=?2 THEN parents END
             FROM daily_new INDEXED BY daily_new_lane
             WHERE day=?1 AND kind='opening' AND generation=0 AND committed=0 LIMIT ?3",
        )?;
        query
            .query_map((day, MAX_PARENT_BYTES, limit + 1), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, usize>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if rows.len() > limit {
        return Ok(false);
    }
    let mut affected = Vec::new();
    for (child, waiting, parents) in rows {
        let Some(parents) = parents else {
            return Ok(false);
        };
        if waiting != 0 {
            let Ok(parents) = serde_json::from_str::<Vec<String>>(&parents) else {
                return Ok(false);
            };
            if parents.iter().any(|id| id == parent) {
                affected.push(child);
            }
        }
    }
    let mut update = db.prepare_cached(
        "UPDATE daily_new SET waiting=waiting-1 WHERE day=?1 AND generation=0
         AND card_id=?2 AND committed=0 AND waiting>0",
    )?;
    for child in affected {
        update.execute((day, child))?;
    }
    Ok(true)
}

fn generation_zero_overflow(db: &Connection, day: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM daily_new INDEXED BY daily_new_lane
         WHERE day=?1 AND kind='opening' AND generation=0 AND committed=0 LIMIT 1 OFFSET ?2)",
        (day, INLINE_NEW_SLOTS),
        |row| row.get(0),
    )?)
}

fn trim_dirty_generation_zero(db: &mut Connection, day: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let clock = clock(&tx)?;
    if clock.current_day.as_deref() == Some(day)
        && self::day(&tx, day)?
            .is_some_and(|day| day.opening_head == 0 && !day.openings_ready(&clock))
    {
        tx.execute(
            "DELETE FROM daily_new WHERE rowid IN (
             SELECT rowid FROM daily_new INDEXED BY daily_new_lane
             WHERE day=?1 AND kind='opening' AND generation=0 AND committed=0 LIMIT ?2)",
            (day, WORKER_UNLOCK_BATCH),
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn pending_unlock(db: &Connection, generation: i64) -> Result<Option<String>> {
    Ok(db
        .prepare_cached(
            "SELECT parent FROM daily_new_unlock WHERE generation=?1 ORDER BY parent LIMIT 1",
        )?
        .query_row([generation], |row| row.get(0))
        .optional()?)
}

/// Apply the accepted parent once to each affected child. Unrelated ready
/// slots keep their membership and committed route certificates.
fn unlock_children(
    db: &Connection,
    day: &str,
    generation: i64,
    parent: &str,
    batch: usize,
) -> Result<bool> {
    let mut query = db.prepare_cached(
        "SELECT child FROM daily_new_parent WHERE generation=?1 AND parent=?2 ORDER BY child LIMIT ?3",
    )?;
    let mut children = query
        .query_map((generation, parent, batch + 1), |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = children.len() > batch;
    children.truncate(batch);
    let mut unlock = db.prepare_cached(
        "UPDATE daily_new SET waiting=waiting-1
         WHERE day=?1 AND generation=?2 AND card_id=?3 AND committed=0 AND waiting>0",
    )?;
    let mut remove = db.prepare_cached(
        "DELETE FROM daily_new_parent WHERE generation=?1 AND parent=?2 AND child=?3",
    )?;
    for child in children {
        unlock.execute((day, generation, &child))?;
        remove.execute((generation, parent, &child))?;
    }
    Ok(more)
}

/// Apply already accepted parent unlocks to just the next addressed member.
/// The worker retains its marker and all other children. Only a matching
/// deferred parent record authorizes the decrement; a retained pass alone
/// is insufficient evidence of acceptance.
pub(crate) fn resolve_pass_unlocks(
    db: &Connection, key: &str, card: &str, prior: &[opening_pass::Member],
) -> Result<()> {
    let Some(day) = day(db, key)? else { return Ok(()) };
    if day.opening_head == 0 || !day.openings_ready(&clock(db)?)
        || pending_unlock(db, day.opening_head)?.is_none()
    {
        return Ok(());
    }
    let generation = day.opening_head;
    let mut applied = 0;
    for parent in prior.iter().take(opening_pass::MAX_GROUP_MEMBERS)
        .filter(|member| member.introduction)
    {
        if applied == ANSWER_UNLOCK_BATCH { break }
        let removed = db.execute(
            "DELETE FROM daily_new_parent WHERE (generation,parent,child)=(?1,?2,?3)
             AND EXISTS(SELECT 1 FROM daily_new_unlock WHERE (generation,parent)=(?1,?2))
             AND EXISTS(SELECT 1 FROM daily_new WHERE day=?4 AND generation=?1
                        AND card_id=?3 AND committed=0 AND waiting>0)",
            (generation, &parent.card, card, key),
        )?;
        if removed != 0 {
            db.execute(
                "UPDATE daily_new SET waiting=waiting-1 WHERE day=?1 AND generation=?2
                 AND card_id=?3 AND committed=0 AND waiting>0",
                (key, generation, card),
            )?;
            applied += removed;
        }
    }
    Ok(())
}

fn drain_unlock(db: &mut Connection, day: &str, generation: i64, parent: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let clock = clock(&tx)?;
    if clock.current_day.as_deref() == Some(day)
        && self::day(&tx, day)?
            .is_some_and(|day| day.opening_head == generation && day.openings_ready(&clock))
        && !unlock_children(&tx, day, generation, parent, WORKER_UNLOCK_BATCH)?
    {
        tx.execute(
            "DELETE FROM daily_new_unlock WHERE generation=?1 AND parent=?2",
            (generation, parent),
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn has_unseen_opening_commitment(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM prepared_queue INDEXED BY prepared_reserved_new
        WHERE kind='opening' AND active=1 AND reserved=1 AND due_at IS NULL
          AND EXISTS(SELECT 1 FROM active_cards WHERE id=prepared_queue.card_id))",
        [],
        |r| r.get(0),
    )?)
}

/// Fence due snapshots and their summary when authoritative reply membership changes.
pub(crate) fn opening_catalog_changed(db: &Connection) -> Result<()> {
    db.execute(
        "UPDATE daily_clock SET coverage=coverage+1 WHERE singleton=1",
        [],
    )?;
    db.execute(
        "UPDATE daily_day SET due_head=NULL,due_coverage=NULL
         WHERE day=(SELECT current_day FROM daily_clock) AND due_head IS NOT NULL",
        [],
    )?;
    Ok(())
}

fn all_lanes_ready(db: &Connection, day: &Day, clock: &Clock) -> Result<bool> {
    let openings_needed =
        day.opening_limit != 0 && taking_new(db)? || has_unseen_opening_commitment(db)?;
    Ok(due_and_tactics_ready(db, day, clock)?
        && (!openings_needed
            || day.openings_ready(clock) && pending_unlock(db, day.opening_head)?.is_none()))
}

fn due_and_tactics_ready(db: &Connection, day: &Day, clock: &Clock) -> Result<bool> {
    Ok(day.due_head.is_some() && (day.tactics == Some(clock.tactics) || !day.new_tactics_enabled(db)?))
}

pub(crate) enum MaintenanceOrder {
    Preparing,
    Offer(order::ReadyGeneration),
    NoTacticOffer,
}

pub(crate) fn maintenance_order(db: &Connection, now: i64) -> Result<MaintenanceOrder> {
    let key = day_at(now)?;
    let Some(order) = order::published_order(db, &key)? else {
        return Ok(MaintenanceOrder::Preparing);
    };
    let Some(day) = day(db, &key)? else {
        return Ok(MaintenanceOrder::Preparing);
    };
    let clock = clock(db)?;
    if !due_and_tactics_ready(db, &day, &clock)? {
        return Ok(MaintenanceOrder::Preparing);
    }
    if order.remaining {
        return Ok(MaintenanceOrder::Offer(order.generation));
    }
    if order.empty || order.complete {
        return Ok(MaintenanceOrder::NoTacticOffer);
    }
    // A consumed partial window still has to publish a replacement.
    Ok(MaintenanceOrder::Preparing)
}

pub fn counts(db: &Connection, now: i64) -> Result<Option<Value>> {
    let Some(day) = day(db, &day_at(now)?)? else {
        return Ok(None);
    };
    let clock = clock(db)?;
    let opening_enabled = day.opening_limit != 0 && taking_new(db)?;
    let openings = opening_enabled && day.openings_ready(&clock);
    let tactics_ready = day.tactics == Some(clock.tactics);
    let tactics_enabled = day.new_tactics_enabled(db)?;
    let tactics = tactics_enabled && tactics_ready;
    let new_incomplete = (opening_enabled && !openings) || (tactics_enabled && !tactics_ready);
    let due_head = day.due_head.filter(|_| day.due_coverage == Some(clock.coverage));
    let mut new = 0;
    if openings {
        new += lane_size(db, &day, "opening")?.0;
    }
    if tactics {
        new += lane_size(db, &day, "tactic")?.0;
    }
    let (mut reviews, due_window): (u32, u32) = db.query_row(
        "WITH candidates AS MATERIALIZED(
            SELECT card_id FROM daily_due WHERE day=?1 AND generation=?2 LIMIT 10001)
         SELECT coalesce(sum(NOT EXISTS(
             SELECT 1 FROM study_card_holds h WHERE h.card=candidates.card_id
               AND (h.until_day IS NULL OR h.until_day>?1))),0),count(*) FROM candidates",
        (&day.key, due_head),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (committed_new, committed_due, committed_captured, committed_games, incomplete_pending): (i64, u32, u32, u32, bool) = db.query_row(
        "WITH pending AS MATERIALIZED (
           SELECT card_id FROM queue_pending ORDER BY available_after,accepted_at,card_id LIMIT 10001
         ), committed(card_id) AS (
           SELECT q.card_id FROM queue_issued q
           WHERE NOT EXISTS(SELECT 1 FROM opening_game_lease g
                            WHERE g.work=q.work AND g.introduction=1)
           UNION SELECT card_id FROM pending
         )
         SELECT coalesce(sum(p.due_at IS NULL AND p.tactic_source IS NULL),0),
           coalesce(sum(p.due_at IS NOT NULL),0),
           coalesce(sum(p.due_at IS NULL AND p.tactic_source='captured'),0),
           coalesce(sum(p.due_at IS NULL AND p.tactic_source='games'),0),
           (SELECT count(*) FROM pending)=10001
         FROM committed c CROSS JOIN prepared_queue p ON p.card_id=c.card_id
         WHERE p.active=1 AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
           AND p.tactic_hold_until IS NOT '~~' AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
           AND NOT EXISTS(SELECT 1 FROM daily_due d
             WHERE d.day=?1 AND d.generation=?2 AND d.card_id=c.card_id)",
        (&day.key, due_head),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let incomplete_due = due_head.is_none() || (due_window == 10001 && reviews != due_window);
    let (captured, games): (u32, u32) = db.query_row(
        "SELECT (SELECT count(*) FROM (
           SELECT 1 FROM prepared_queue INDEXED BY prepared_immediate_tactic
           WHERE active=1 AND reserved=0 AND due_at IS NULL
             AND tactic_source='captured' AND tactic_hold_until IS NULL
           LIMIT 10001
         )), (SELECT count(*) FROM (
           SELECT 1 FROM prepared_queue INDEXED BY prepared_immediate_game
           WHERE active=1 AND reserved=0 AND due_at IS NULL
             AND tactic_source='games' AND tactic_hold_until IS NULL
             AND game_played_day BETWEEN ?1 AND ?2 LIMIT 10001
         ))",
        (game_puzzle_start(&day.key)?, &day.key),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    reviews += committed_due;
    new += committed_new;
    let cap = crate::queue::COUNT_CAP as u32;
    // The bounded pending prefix can omit any category. Its observed zero is
    // a lower bound too, never proof that the remaining source is empty.
    let capped = |count: u32, incomplete: bool| {
        if incomplete || count > cap {
            json!({"at_least":count.min(cap)})
        } else {
            json!(count)
        }
    };
    let new = capped(u32::try_from(new)?, new_incomplete || incomplete_pending);
    let reviews = capped(reviews, incomplete_due || incomplete_pending);
    let captured = captured + committed_captured;
    let games = games + committed_games;
    let immediate = capped(captured + games, incomplete_pending);
    let captured = capped(captured, incomplete_pending);
    let games = capped(games, incomplete_pending);
    // Empty Study uses order availability separately from the header totals.
    let order = order::published_order(db, &day.key)?;
    let order_has_work = order.as_ref().and_then(|order| {
        if order.remaining {
            Some(true)
        } else if order.complete && !order.unavailable_openings {
            Some(false)
        } else {
            None
        }
    });
    let order_ready = order.is_some_and(|order| (order.remaining || order.complete) && !order.unavailable_openings);
    Ok(Some(
        json!({"day":day.key,"dataset":db::dataset(db)?,"new":new,"reviews":reviews,
        "immediate":immediate,"captured":captured,"games":games,"opening_order":day.source,
        "order_has_work":order_has_work,
        "preparing":new_incomplete || incomplete_due || incomplete_pending || !order_ready || !all_lanes_ready(db,&day,&clock)?}),
    ))
}

#[derive(Clone)]
struct Due {
    card: String,
    schedule: i64,
    group: Option<String>,
    slot: Option<i64>,
}

#[cfg(test)]
fn due_rows(db: &Connection, day: &Day) -> Result<Vec<Due>> {
    daily_plan::complete_inline(capture_due_rows(db, day, &Quantum::default()))
}

async fn capture_due_rows(db: &Connection, day: &Day, quantum: &Quantum) -> Result<Vec<Due>> {
    #[cfg(test)]
    DUE_CAPTURE_FIXTURE.with(|fixture| {
        if let Some(captures) = fixture.borrow().as_ref() {
            captures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    });
    let bank = crate::opening_rank::active_bank(db)?;
    let mut stmt = db.prepare(&format!(
        "WITH page AS MATERIALIZED (
           SELECT card_id,due_at,schedule_version,availability_version,tactic_hold_until,tactic_source,game_played_day,game_recency_exempt,
                  scope_{bank},slot_{bank}
           FROM prepared_queue INDEXED BY prepared_due
           WHERE active=1 AND reserved=0 AND kind=?1 AND due_at IS NOT NULL AND due_at<=?2
             AND (due_at,card_id)>(?3,?4)
           ORDER BY due_at,card_id LIMIT ?5
         )
         SELECT card_id,due_at,schedule_version,scope_{bank},slot_{bank},
           (?1='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=page.card_id))
           AND tactic_hold_until IS NOT '~~' AND schedule_version<=?9 AND availability_version<=?6
           AND (tactic_source IS NOT 'games' OR game_recency_exempt=1 OR game_played_day BETWEEN ?8 AND ?7)
           AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=page.card_id AND (h.until_day IS NULL OR h.until_day>?7))
           AND NOT EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=page.card_id)
         FROM page ORDER BY due_at,card_id"
    ))?;
    let game_start = game_puzzle_start(&day.key)?;
    let schedule_water: i64 = db.query_row("SELECT coalesce((SELECT sequence FROM review_schedule_rebase WHERE day=?1),?2)", (&day.key,day.high_water), |r| r.get(0))?;
    let mut streams = [std::collections::VecDeque::new(), std::collections::VecDeque::new()];
    let mut bytes = 0;
    for (kind, stream) in ["opening", "tactic"].into_iter().zip(&mut streams) {
        let mut after = (i64::MIN, String::new());
        loop {
            quantum.checkpoint().await;
            let mut rows = stmt.query((
                kind, day.cutoff, after.0, &after.1, BATCH, day.high_water, &day.key, &game_start, schedule_water,
            ))?;
            let mut scanned = 0;
            while let Some(row) = rows.next()? {
                let card: String = row.get(0)?;
                let due: i64 = row.get(1)?;
                after = (due, card.clone());
                scanned += 1;
                if row.get::<_, bool>(5)? {
                    let group: Option<String> = row.get(3)?;
                    bytes += card.len() + group.as_ref().map_or(0, String::len) + size_of::<Due>();
                    ensure!(bytes <= CAPTURE_BYTES, "Daily due snapshot exceeds its byte budget");
                    stream.push_back((due, Due {
                        card, schedule: row.get(2)?, group, slot: row.get(4)?,
                    }));
                }
            }
            if scanned < BATCH {
                break;
            }
        }
    }
    let mut items = Vec::with_capacity(streams.iter().map(|stream| stream.len()).sum());
    loop {
        quantum.checkpoint().await;
        let stream = match (streams[0].front(), streams[1].front()) {
            (None, None) => break,
            (Some(_), None) => 0,
            (None, Some(_)) => 1,
            (Some((left_at, left)), Some((right_at, right))) =>
                usize::from((right_at, &right.card) < (left_at, &left.card)),
        };
        items.push(streams[stream].pop_front().expect("nonempty due lane").1);
    }
    // The earliest outstanding due opening activates its Coverage group. Within it,
    // the report's saved slot wins. The tactic stream keeps chronological order.
    let mut groups: HashMap<String, BTreeMap<(i64, usize), usize>> = HashMap::new();
    for (index, due) in items.iter().enumerate() {
        quantum.checkpoint().await;
        if let Some((group, slot)) = due.group.as_ref().zip(due.slot) {
            groups
                .entry(group.clone())
                .or_default()
                .insert((slot, index), index);
        }
    }
    let mut items: Vec<_> = items.into_iter().map(Some).collect();
    let mut ordered = Vec::with_capacity(items.len());
    for index in 0..items.len() {
        while let Some(row) = &items[index] {
            quantum.checkpoint().await;
            let head = row
                .group
                .as_ref()
                .and_then(|group| groups.get_mut(group))
                .and_then(BTreeMap::pop_first)
                .map_or(index, |(_, index)| index);
            ordered.push(items[head].take().context("Duplicate prepared due slot")?);
        }
    }
    Ok(ordered)
}

#[cfg(test)]
fn stage_due(
    db: &mut Connection,
    day: &Day,
    generation: i64,
    start: usize,
    rows: &[Due],
) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    write_due_rows(&tx, day, generation, start, rows)?;
    tx.commit()?;
    Ok(())
}

fn stage_current_due(
    db: &mut Connection,
    day: &Day,
    basis: DueBasis,
    start: usize,
    rows: &[Due],
    now: i64,
) -> Result<bool> {
    let tx = db.transaction_with_behavior(Immediate)?;
    if !basis.current(&tx, &day.key, now)? {
        return Ok(false);
    }
    write_due_rows(&tx, day, basis.generation, start, rows)?;
    tx.commit()?;
    Ok(true)
}

#[derive(Clone, Copy)]
struct DueBasis {
    coverage: i64,
    generation: i64,
}

impl DueBasis {
    fn current(&self, db: &Connection, key: &str, now: i64) -> Result<bool> {
        if day_at(now)? != key {
            return Ok(false);
        }
        Ok(db.query_row(
            "SELECT current_day=?1 AND coverage=?2 AND due_generation=?3 FROM daily_clock",
            (key, self.coverage, self.generation),
            |row| row.get(0),
        )?)
    }
}

fn write_due_rows(
    tx: &Connection,
    day: &Day,
    generation: i64,
    start: usize,
    rows: &[Due],
) -> Result<()> {
    let mut insert = tx.prepare_cached(
        "INSERT INTO daily_due
        SELECT ?1,?2,p.card_id,p.kind,?3,p.schedule_version FROM prepared_queue p
        WHERE p.card_id=?4 AND p.active=1 AND p.reserved=0 AND p.schedule_version=?5
          AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
          AND p.availability_version<=?6
          AND (p.tactic_source IS NOT 'games' OR p.game_recency_exempt=1 OR p.game_played_day BETWEEN ?7 AND ?1)
          AND p.tactic_hold_until IS NOT '~~' AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
          AND NOT EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id)",
    )?;
    let game_start = game_puzzle_start(&day.key)?;
    for (offset, due) in rows.iter().enumerate() {
        insert.execute(params![
            day.key,
            generation,
            start + offset,
            due.card,
            due.schedule,
            day.high_water,
            game_start
        ])?;
    }
    Ok(())
}

fn activate_due(db: &Connection, day: &str, generation: i64, coverage: i64) -> Result<()> {
    db.execute(
        "UPDATE daily_day SET due_head=?2,due_coverage=?3 WHERE day=?1 AND
       (SELECT current_day=?1 AND coverage=?3 FROM daily_clock)",
        (day, generation, coverage),
    )?;
    Ok(())
}

#[cfg(test)]
fn publish_due(db: &mut Connection, day: &str, generation: i64, coverage: i64) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    activate_due(&tx, day, generation, coverage)?;
    tx.commit()?;
    Ok(())
}

fn reserve_due_generation(db: &mut Connection, day: &str) -> Result<Option<i64>> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let deleted = tx.execute(
        "DELETE FROM daily_due WHERE rowid IN (
        SELECT rowid FROM daily_due WHERE day=?1
          AND generation=(SELECT due_generation FROM daily_clock)
          AND generation IS NOT (SELECT due_head FROM daily_day WHERE day=?1) LIMIT 64)",
        [day],
    )?;
    let generation = if deleted == 0 {
        Some(tx.query_row(
            "UPDATE daily_clock SET due_generation=due_generation+1 RETURNING due_generation",
            [],
            |r| r.get(0),
        )?)
    } else {
        None
    };
    tx.commit()?;
    Ok(generation)
}

struct Draft {
    selected: Vec<(Selection, i64)>,
    kind: &'static str,
    version: i64,
    source: &'static str,
    priority: i64,
    staged: Option<i64>,
}

fn lane_size(db: &Connection, day: &Day, kind: &str) -> Result<(i64, i64)> {
    Ok(db
        .query_row(
            "SELECT total,ready FROM daily_new_size WHERE day=?1 AND kind=?2 AND generation=?3",
            (&day.key, kind, day.head(kind)),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or_default())
}

fn charged(db: &Connection, day: &Day, kind: &str) -> Result<usize> {
    Ok(db.query_row(
        "SELECT CASE ?2 WHEN 'opening' THEN opening_charged ELSE tactic_charged END
         FROM daily_day WHERE day=?1",
        (&day.key, kind),
        |r| r.get(0),
    )?)
}

#[cfg(test)]
fn tactic_draft(db: &Connection, day: &Day, version: i64) -> Result<Draft> {
    let limit = day.tactic_limit.saturating_sub(charged(db, day, "tactic")?);
    let mut draft = tactic_lane_draft(version);
    let mut after = String::new();
    loop {
        let page = capture_tactic_page(db, day, &after, limit - draft.selected.len())?;
        draft.selected.extend(page.selected);
        if page.complete {
            return Ok(draft);
        }
        after = page.after;
    }
}

fn tactic_lane_draft(version: i64) -> Draft {
    Draft {
        selected: Vec::new(),
        kind: "tactic",
        version,
        priority: 0,
        staged: None,
        source: "standard",
    }
}

#[cfg(test)]
thread_local! {
    static TACTIC_CAPTURE_TEST_BYTES: Cell<Option<usize>> = const { Cell::new(None) };
}

struct TacticPage {
    selected: Vec<(Selection, i64)>,
    after: String,
    complete: bool,
}

fn capture_tactic_page(db: &Connection, day: &Day, after: &str, remaining: usize) -> Result<TacticPage> {
    let mut page = TacticPage { selected: Vec::new(), after: after.into(), complete: true };
    if remaining == 0 {
        return Ok(page);
    }
    let mut query = db.prepare_cached(
        "WITH page AS MATERIALIZED (
           SELECT card_id,availability_version,schedule_version
           FROM prepared_queue INDEXED BY prepared_ordinary_tactic
           WHERE kind='tactic' AND active=1 AND reserved=0 AND due_at IS NULL
             AND tactic_source IS NULL AND card_id>?1
           ORDER BY card_id LIMIT ?2
         )
         SELECT card_id,availability_version,
           availability_version<=?3 AND schedule_version<=?3
           AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=page.card_id AND (h.until_day IS NULL OR h.until_day>?4))
           AND NOT EXISTS(SELECT 1 FROM daily_new n WHERE n.day=?4 AND n.generation=0 AND n.card_id=page.card_id AND n.committed=1)
         FROM page ORDER BY card_id",
    )?;
    // The page can insert at most 126 rows including the count trigger,
    // leaving room for stage expiry renewal in the same write transaction.
    let page_size = (BATCH - 1).min(remaining);
    let mut rows = query.query((after, page_size, day.high_water, &day.key))?;
    let mut scanned = 0;
    let mut bytes = 0;
    let budget = CAPTURE_BYTES;
    #[cfg(test)]
    let budget = TACTIC_CAPTURE_TEST_BYTES.with(|bytes| bytes.get().unwrap_or(budget));
    while let Some(row) = rows.next()? {
        let card = row.get_ref(0)?.as_str()?;
        let eligible = row.get::<_, bool>(2)?;
        let cost = card.len() * 2 + size_of::<(Selection, i64)>();
        ensure!(cost <= budget, "Tactic address exceeds its capture budget");
        if bytes + cost > budget {
            page.complete = false;
            return Ok(page);
        }
        bytes += cost;
        page.after.clear();
        page.after.push_str(card);
        scanned += 1;
        if eligible {
            page.selected.push((Selection { card: card.into(), waiting_on: Vec::new() }, row.get(1)?));
        }
    }
    page.complete = scanned < page_size || page.selected.len() == remaining;
    Ok(page)
}

#[derive(Clone)]
struct TacticBuild {
    day: Day,
    version: i64,
    generation: Option<i64>,
    limit: usize,
    after: String,
    count: usize,
    request: Option<String>,
}

enum TacticPreparation {
    More,
    Complete { draft: Draft, count: usize },
}

async fn prepare_tactic_page(
    tx: rusqlite::Transaction<'_>,
    preparation: Preparation<'_>,
    day: &Day,
    version: i64,
    limit: usize,
    addition: Option<(&str, usize)>,
    deadline: Instant,
    progress: &RefCell<Option<TacticBuild>>,
) -> Result<TacticPreparation> {
    let request = addition.map(|(request, _)| request);
    // The same Queue fence authorizes every snapshot and the final head
    // switch. The cursor is private, and the previous head stays published.
    let previous = progress.borrow().clone();
    let mut build = match previous {
        Some(build) if build.request.as_deref() == request && build.limit == limit
            && build.version == version && build.day.key == day.key
            && draft_current(&tx, &build.day, &tactic_lane_draft(build.version))? => build,
        _ => {
            progress.take();
            TacticBuild {
                day: day.clone(),
                version,
                generation: None,
                limit,
                after: String::new(),
                count: 0,
                request: request.map(str::to_owned),
            }
        }
    };
    let page = capture_tactic_page(&tx, &build.day, &build.after, limit - build.count)?;
    tx.commit()?;

    let mut draft = tactic_lane_draft(version);
    if page.complete && build.generation.is_none()
        && match addition {
            Some((_, prior_limit)) => page.selected.len() <= prior_limit,
            None => day.tactic_limit <= INLINE_NEW_SLOTS && day.tactic_head == 0,
        }
    {
        let count = page.selected.len();
        draft.selected = page.selected;
        return Ok(TacticPreparation::Complete { draft, count });
    }
    let generation = match build.generation {
        Some(generation) => generation,
        None => preparation.write_resumable(deadline, stage_allocation(day.key.clone(), "tactic")).await?,
    };
    let count = build.count;
    let selected = page.selected.len();
    let write_day = build.day.clone();
    let fence = tactic_lane_draft(build.version);
    let staged = preparation.write_resumable(deadline, move |db| {
        let tx = db.transaction_with_behavior(Immediate)?;
        let now = Utc::now().timestamp();
        if day_at(now)? != write_day.key || !draft_current(&tx, &write_day, &fence)? {
            return Ok(false);
        }
        if staged_slot_count(&tx, generation, now)? != Some(count) {
            return Ok(false);
        }
        #[cfg(test)]
        let writes_before = tx.total_changes();
        tx.execute("UPDATE daily_new_stage SET expires=?2 WHERE generation=?1",
            (generation, now + 120))?;
        insert_slots(&tx, &write_day.key, "tactic", generation, count, &page.selected)?;
        if staged_slot_count(&tx, generation, now)? != Some(count + selected) {
            return Ok(false);
        }
        #[cfg(test)]
        assert!(tx.total_changes() - writes_before <= 128, "Tactic page exceeded the writer budget");
        tx.commit()?;
        Ok(true)
    }).await?;
    if !staged {
        progress.take();
        return Ok(TacticPreparation::More);
    }
    build.generation = Some(generation);
    build.count += selected;
    build.after = page.after;
    let count = build.count;
    progress.replace(Some(build));
    if page.complete {
        draft.staged = Some(generation);
        Ok(TacticPreparation::Complete { draft, count })
    } else {
        Ok(TacticPreparation::More)
    }
}

struct Authored {
    basis: String,
    projection: daily_openings::OpeningProjection,
    replies: Vec<ForecastReply>,
    keys: Vec<String>,
}

impl Authored {
    fn request(self) -> Request {
        Request {
            profile: daily_forecast::PROFILE.to_owned(),
            basis: self.basis,
            routes: self.projection.routes,
            replies: self.replies,
            cards: self.keys,
        }
    }
}

struct AuthoredRows {
    basis: String,
    lines: Vec<SavedLine>,
    replies: Vec<Reply>,
    forecast_replies: Vec<ForecastReply>,
    keys: Vec<String>,
    projection: Projection,
    // Full authored ordinal cost, less any already charged saved order.
    // Reserved only when deciding whether optional encounter scores fit.
    rank_reserve: usize,
    bytes: usize,
}

impl AuthoredRows {
    fn compile(self, stop: impl Fn() -> bool) -> Result<Authored> {
        let projection =
            daily_openings::compile_openings(&self.lines, &self.replies, self.projection, stop)?;
        Ok(Authored {
            basis: self.basis,
            projection,
            replies: self.forecast_replies,
            keys: self.keys,
        })
    }

    async fn compile_resumable(
        self,
        checkpoint: impl AsyncFn() -> bool,
        stopped: impl Fn() -> bool,
    ) -> Result<Authored> {
        let projection = daily_openings::compile_resumable(
            &self.lines, &self.replies, self.projection, checkpoint, stopped,
        ).await?;
        Ok(Authored {
            basis: self.basis,
            projection,
            replies: self.forecast_replies,
            keys: self.keys,
        })
    }

}

#[cfg(test)]
fn authored(db: &Connection, day: &Day, clock: &Clock, projection: Projection) -> Result<Authored> {
    authored_rows(db, day, clock, projection, None)?.compile(|| false)
}

fn authored_rows(
    db: &Connection,
    day: &Day,
    clock: &Clock,
    projection: Projection,
    scope: Option<&focus::Scope>,
) -> Result<AuthoredRows> {
    daily_plan::complete_inline(capture_authored_rows(db, day, clock, projection, scope, async || false))
}

async fn capture_authored_rows(
    db: &Connection,
    day: &Day,
    clock: &Clock,
    projection: Projection,
    scope: Option<&focus::Scope>,
    stopped: impl AsyncFn() -> bool,
) -> Result<AuthoredRows> {
    if matches!(projection, Projection::Prerequisites) {
        return capture_prerequisites(db, day, clock, scope, stopped).await;
    }
    let include_forecast = matches!(projection, Projection::Forecast);
    let basis = format!("{}:{}:{}", db::dataset(db)?, day.key, clock.authoring);
    let mut bytes = 0;
    let mut lines = Vec::new();
    // Keep the selected scope indexed and measure the published text before loading it.
    let route_filter = if scope.is_some() {
        " WHERE (a.repertoire_id,a.color)=(?1,?2)"
    } else {
        ""
    };
    let order = if include_forecast { " ORDER BY a.id" } else { "" };
    let mut stmt = db.prepare(&format!(
        "SELECT a.id,a.repertoire_id,a.color,a.start_at,octet_length(a.route)
         FROM active_opening_routes a{route_filter}{order}",
    ))?;
    let mut load_route = db.prepare_cached(
        "SELECT CASE WHEN octet_length(route)<=?2 THEN route END
         FROM active_opening_routes WHERE id=?1",
    )?;
    let mut rows = match scope {
        Some(scope) => stmt.query((&scope.repertoire, &scope.color))?,
        None => stmt.query([])?,
    };
    loop {
        ensure!(!stopped().await, OpeningProjectionExpired);
        let Some(r) = rows.next()? else { break };

        let route_bytes: usize = r.get::<_, Option<_>>(4)?.ok_or(Preparing)?;
        ensure!(route_bytes <= crate::catalog::MAX_PUBLISHED_ROUTE_BYTES, Preparing);
        bytes += route_bytes + r.get_ref(1)?.as_str()?.len() + std::mem::size_of::<SavedLine>();
        ensure!(bytes <= CAPTURE_BYTES, Preparing);
        let id = r.get_ref(0)?.as_str()?;
        let mut payloads = load_route.query((id, route_bytes))?;
        let payload = payloads.next()?.ok_or(Preparing)?;
        let route = payload.get_ref(0)?.as_str().map_err(|_| Preparing)?;
        lines.push(SavedLine {
            repertoire: r.get(1)?,
            color: r.get(2)?,
            route: serde_json::from_str(route)?,
            start_at: r.get(3)?,
        });
    }
    let mut replies = Vec::new();
    let mut forecast_replies = Vec::new();
    let mut keys = Vec::new();
    let metadata_columns = if include_forecast {
        "color,octet_length(fen)"
    } else {
        "NULL,NULL"
    };
    let fen_column = if include_forecast {
        "CASE WHEN octet_length(fen)<=?3 THEN fen END"
    } else {
        "NULL"
    };
    let reply_query = if scope.is_some() {
        "SELECT c.id,c.repertoire_id,c.position_id,octet_length(c.answers),NULL,NULL
         FROM active_opening_position c CROSS JOIN cards payload ON payload.id=c.id
         WHERE (c.repertoire_id,c.color)=(?1,?2) AND payload.retired=0"
            .to_owned()
    } else {
        format!(
            "SELECT id,repertoire_id,position_id,octet_length(answers),{metadata_columns}
             FROM active_cards a WHERE kind='opening'{order}"
        )
    };
    let mut stmt = db.prepare(&reply_query)?;
    let mut load_reply = db.prepare(&format!(
        "SELECT CASE WHEN octet_length(answers)<=?2 THEN answers END,{fen_column}
         FROM cards WHERE id=?1"
    ))?;
    let mut rows = match scope {
        Some(scope) => stmt.query((&scope.repertoire, &scope.color))?,
        None => stmt.query([])?,
    };
    loop {
        ensure!(!stopped().await, OpeningProjectionExpired);
        let Some(r) = rows.next()? else { break };

        let card: String = r.get(0)?;
        let repertoire: String = r.get(1)?;
        let position_id: String = r.get(2)?;
        let answer_bytes: usize = r.get(3)?;
        let color: Option<String> = r.get(4)?;
        let fen_bytes: Option<usize> = r.get(5)?;
        bytes += color.as_ref().map_or(0, String::len)
            + fen_bytes.unwrap_or(0)
            + if include_forecast {
                std::mem::size_of::<ForecastReply>()
            } else {
                0
            }
            + card.len()
            + repertoire.len()
            + position_id.len()
            + answer_bytes
            + std::mem::size_of::<Reply>();
        ensure!(bytes <= CAPTURE_BYTES, Preparing);
        let mut payloads = if let Some(fen_bytes) = fen_bytes {
            load_reply.query((&card, answer_bytes, fen_bytes))?
        } else {
            load_reply.query((&card, answer_bytes))?
        };
        let payload = payloads.next()?.ok_or(Preparing)?;
        let answers = payload.get_ref(0)?.as_str().map_err(|_| Preparing)?;
        let fen: Option<String> = payload.get(1)?;
        if let Ok(answers) = serde_json::from_str::<Vec<String>>(answers)
            && !answers.is_empty()
        {
            if let ([answer], Some(color), Some(fen)) = (answers.as_slice(), color, fen) {
                forecast_replies.push(ForecastReply {
                    repertoire: repertoire.clone(),
                    color,
                    fen,
                    movement: answer.clone(),
                    card: card.clone(),
                });
            }
            replies.push(Reply {
                card: card.clone(),
                repertoire,
                position_id,
                answers,
            });
        }
        keys.push(card);
    }
    Ok(AuthoredRows {
        basis,
        lines,
        replies,
        forecast_replies,
        keys,
        projection,
        rank_reserve: 0,
        bytes,
    })
}

async fn capture_prerequisites(
    db: &Connection,
    day: &Day,
    clock: &Clock,
    scope: Option<&focus::Scope>,
    stopped: impl AsyncFn() -> bool,
) -> Result<AuthoredRows> {
    PrerequisiteCapture::new(db, day, clock, scope)?
        .resume(db, &stopped).await?.context(OpeningProjectionExpired)
}

struct PrerequisiteCapture {
    rows: Option<AuthoredRows>,
    scopes: VecDeque<(String, String)>,
    last_scope: Option<(String, String)>,
    scoped: bool,
    scope: Option<(String, String)>,
    cursor: String,
    reading_routes: bool,
    routes: VecDeque<crate::opening_catalog::daily_reads::RouteRow>,
    replies: VecDeque<crate::opening_catalog::daily_reads::ReplyRow>,
}

impl PrerequisiteCapture {
    fn new(db: &Connection, day: &Day, clock: &Clock, scope: Option<&focus::Scope>) -> Result<Self> {
        Ok(Self {
            rows: Some(AuthoredRows {
                basis: format!("{}:{}:{}", db::dataset(db)?, day.key, clock.authoring),
                lines: Vec::new(),
                replies: Vec::new(),
                forecast_replies: Vec::new(),
                keys: Vec::new(),
                projection: Projection::Prerequisites,
                rank_reserve: 0,
                bytes: 0,
            }),
            scopes: scope.map(|scope| (scope.repertoire.clone(), scope.color.clone())).into_iter().collect(),
            last_scope: None,
            scoped: scope.is_some(),
            scope: None,
            cursor: String::new(),
            reading_routes: true,
            routes: VecDeque::new(),
            replies: VecDeque::new(),
        })
    }

    async fn resume(
        &mut self,
        db: &Connection,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<AuthoredRows>> {
        use crate::opening_catalog::daily_reads;

        while !stopped().await {
            if self.scope.is_none() {
                if self.scopes.is_empty() && !self.scoped {
                    self.scopes = daily_reads::scopes_after(db, self.last_scope.as_ref())?.into();
                    self.last_scope = self.scopes.back().cloned();
                }
                self.scope = self.scopes.pop_front();
                if self.scope.is_none() {
                    return Ok(self.rows.take());
                }
            }
            let (repertoire, color) = self.scope.as_ref().unwrap();
            let result = self.rows.as_mut().unwrap();
            if self.reading_routes {
                if self.routes.is_empty() {
                    self.routes = daily_reads::routes_after(
                        db, repertoire, color, &self.cursor, None, CAPTURE_BYTES - result.bytes,
                    )?.into();
                    if self.routes.is_empty() {
                        self.cursor.clear();
                        self.reading_routes = false;
                    }
                    continue;
                }
                let row = self.routes.pop_front().unwrap();
                let route = row.route.ok_or(Preparing)?;
                result.bytes += route.len() + repertoire.len() + color.len() + size_of::<SavedLine>();
                ensure!(result.bytes <= CAPTURE_BYTES, Preparing);
                result.lines.push(SavedLine {
                    repertoire: repertoire.clone(),
                    color: color.clone(),
                    route: serde_json::from_str(&route)?,
                    start_at: row.start_at,
                });
                self.cursor = row.line;
            } else {
                if self.replies.is_empty() {
                    self.replies = daily_reads::replies_after(db, repertoire, color, &self.cursor)?.into();
                    if self.replies.is_empty() {
                        self.scope = None;
                        self.cursor.clear();
                        self.reading_routes = true;
                    }
                    continue;
                }
                let row = self.replies.pop_front().unwrap();
                self.cursor = row.card.clone();
                if !row.active {
                    continue;
                }
                let answers = row.answers.ok_or(Preparing)?;
                result.bytes += 2 * row.card.len() + row.position.len() + repertoire.len() + answers.len() + size_of::<Reply>();
                ensure!(result.bytes <= CAPTURE_BYTES, Preparing);
                if let Ok(answers) = serde_json::from_str::<Vec<String>>(&answers)
                    && !answers.is_empty()
                {
                    result.replies.push(Reply {
                        card: row.card.clone(),
                        repertoire: repertoire.clone(),
                        position_id: row.position,
                        answers,
                    });
                }
                result.rank_reserve += ordinal_bytes(&row.card);
                result.keys.push(row.card);
            }
        }
        Ok(None)
    }
}

struct Openings<T = Authored> {
    authored: Option<T>,
    focus: Option<(focus::Scope, Vec<focus::FocusCard>)>,
    available: HashMap<String, i64>,
    priority_available: HashMap<String, i64>,
    lifecycles: HashMap<String, i64>,
    schedule_held: HashSet<String>,
    priority_generation: i64,
    rebuild_reserve: usize,
    introduced: HashSet<String>,
    pinned: HashSet<String>,
    limit: usize,
    saved_order: HashMap<String, usize>,
    encounters: HashMap<String, f64>,
}

impl Openings<AuthoredRows> {
    fn compile(self, stop: impl Fn() -> bool) -> Result<Openings> {
        Ok(Openings {
            authored: self.authored.map(|rows| rows.compile(stop)).transpose()?,
            focus: self.focus,
            available: self.available,
            priority_available: self.priority_available,
            lifecycles: self.lifecycles,
            schedule_held: self.schedule_held,
            priority_generation: self.priority_generation,
            rebuild_reserve: self.rebuild_reserve,
            introduced: self.introduced,
            pinned: self.pinned,
            limit: self.limit,
            saved_order: self.saved_order,
            encounters: self.encounters,
        })
    }

    async fn compile_resumable(
        self,
        checkpoint: impl AsyncFn() -> bool,
        stopped: impl Fn() -> bool,
    ) -> Result<Openings> {
        let authored = match self.authored {
            Some(rows) => Some(rows.compile_resumable(checkpoint, stopped).await?),
            None => None,
        };
        Ok(Openings {
            authored,
            focus: self.focus,
            available: self.available,
            priority_available: self.priority_available,
            lifecycles: self.lifecycles,
            schedule_held: self.schedule_held,
            priority_generation: self.priority_generation,
            rebuild_reserve: self.rebuild_reserve,
            introduced: self.introduced,
            pinned: self.pinned,
            limit: self.limit,
            saved_order: self.saved_order,
            encounters: self.encounters,
        })
    }

}

#[cfg(test)]
fn openings(db: &Connection, day: &Day, clock: &Clock) -> Result<Openings> {
    opening_rows(db, day, clock)?.compile(|| false)
}

#[cfg(test)]
fn opening_rows(db: &Connection, day: &Day, clock: &Clock) -> Result<Openings<AuthoredRows>> {
    daily_plan::complete_inline(capture_opening_rows(
        db, day, clock, async || false,
    ))
}

async fn capture_opening_rows(
    db: &Connection,
    day: &Day,
    clock: &Clock,
    stopped: impl AsyncFn() -> bool,
) -> Result<Openings<AuthoredRows>> {
    Ok(capture_opening_input(db, day, clock, false, 0, stopped).await?.0)
}

/// An indexed page may reach the worker quantum before it finishes. Resume
/// from the same snapshot and cursor after yielding to the other Queue lanes.
async fn resume_rebuild_read<T>(
    mut read: impl FnMut() -> Result<T>,
    stopped: &impl AsyncFn() -> bool,
) -> Result<T> {
    loop {
        match read() {
            Err(error) if interrupted(&error) => ensure!(!stopped().await, OpeningProjectionExpired),
            result => return result,
        }
    }
}

async fn capture_opening_input(
    db: &Connection,
    day: &Day,
    clock: &Clock,
    manual_rebuild: bool,
    prefix_bytes: usize,
    stopped: impl AsyncFn() -> bool,
) -> Result<(Openings<AuthoredRows>, usize)> {
    let mut focus = match focus::scope(db, &day.key)? {
        Some(scope) => {
            let cards = scope.cards_resumable(db, &stopped).await?.ok_or(OpeningProjectionExpired)?;
            Some((scope, cards))
        }
        None => None,
    };
    let mut focused = HashSet::new();
    if let Some((_, cards)) = &focus {
        for page in cards.chunks(BATCH) {
            ensure!(!stopped().await, OpeningProjectionExpired);
            focused.extend(page.iter().filter(|entry| entry.teachable).map(|entry| entry.card.as_str()));
        }
    }
    let authored = match &focus {
        Some((scope, _)) if scope.line.is_some() => None,
        _ if manual_rebuild => {
            let mut capture = PrerequisiteCapture::new(db, day, clock, None)?;
            loop {
                match capture.resume(db, &stopped).await {
                    Err(error) if interrupted(&error) => ensure!(!stopped().await, OpeningProjectionExpired),
                    result => break Some(result?.ok_or(OpeningProjectionExpired)?),
                }
            }
        }
        _ => Some(capture_authored_rows(
            db,
            day,
            clock,
            Projection::Prerequisites,
            focus.as_ref().map(|(scope, _)| scope),
            &stopped,
        ).await?),
    };
    let priority = focus.is_none() && clock.priority != 0;
    let mut input = Openings::new_capture(clock);
    input.rebuild_reserve = input.rebuild_reserve.max(prefix_bytes);
    let mut bytes = authored.as_ref().map_or(0, |rows| rows.bytes);
    // Queue leases and released targets protect pending introductions during replanning.
    let mut members = Vec::new();
    match &focus {
        Some((_, cards)) => {
            for page in cards.chunks(BATCH) {
                ensure!(!stopped().await, OpeningProjectionExpired);
                bytes += page.iter().map(|entry| entry.card.len() + size_of::<focus::FocusCard>()).sum::<usize>();
                ensure!(bytes <= CAPTURE_BYTES, Preparing);
                members.extend(page.iter().map(|entry| &entry.card));
            }
        }
        None => {
            for page in authored.as_ref().expect("ordinary opening projection").keys.chunks(BATCH) {
                ensure!(!stopped().await, OpeningProjectionExpired);
                members.extend(page);
            }
        }
    }
    for members in members.chunks(BATCH) {
        ensure!(!stopped().await, OpeningProjectionExpired);
        let mut read = || input.read_member_page(db, day, members, &focused, focus.is_some(), priority, manual_rebuild, &mut bytes);
        if manual_rebuild {
            resume_rebuild_read(read, &stopped).await?;
        } else {
            read()?;
        }
    }
    let saved_order = match &mut focus {
        Some((scope, cards)) if scope.line.is_none() => {
            let order = capture_saved_order(db, day, clock, Some(scope), CAPTURE_BYTES - bytes, false, &stopped).await?;
            order_focus_cards(cards, &order, &stopped).await?;
            order
        }
        Some(_) => HashMap::new(),
        None => capture_saved_order(db, day, clock, None, CAPTURE_BYTES - bytes, manual_rebuild, &stopped).await?,
    };
    input.limit = day.opening_limit.saturating_sub(charged(db, day, "opening")?);
    input.authored = authored;
    input.focus = focus;
    let saved_bytes = saved_order.keys().map(|key| ordinal_bytes(key)).sum::<usize>();
    bytes += saved_bytes;
    input.credit_saved_order(saved_bytes);
    input.saved_order = saved_order;
    // Manual rebuild must capture its mandatory priority proof first.
    if !manual_rebuild || !priority {
        input.capture_scores(db, day, &mut bytes, &stopped).await?;
    }
    Ok((input, bytes))
}

fn ordinal_bytes(key: &str) -> usize {
    key.len() + size_of::<(String, usize)>()
}

#[cfg(test)]
thread_local! {
    static ENCOUNTER_TEST_CAP: Cell<Option<usize>> = const { Cell::new(None) };
}

// SQLite reports the innermost CTE name, which a different query can
// reuse. Instrument the single fixed statement as well for SQL guard tests.
#[cfg(test)]
thread_local! {
    static PREPARING_ENCOUNTERS: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn preparing_encounters() -> bool {
    PREPARING_ENCOUNTERS.get()
}

fn published_encounters(db: &Connection) -> rusqlite::Result<rusqlite::CachedStatement<'_>> {
    #[cfg(test)]
    let _probe = {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) { PREPARING_ENCOUNTERS.set(false); }
        }
        PREPARING_ENCOUNTERS.set(true);
        Reset
    };
    db.prepare_cached(
        "WITH published_encounters AS (
         SELECT c.id,e.score FROM daily_encounter_head h
         CROSS JOIN daily_clock d ON d.authoring=h.authoring
         CROSS JOIN json_each(?2) member
         CROSS JOIN active_cards c ON c.id=member.value
         CROSS JOIN daily_encounter e ON (e.day,e.position)=(h.day,c.position_id)
         WHERE h.day=?1 AND e.score>0)
         SELECT id,score FROM published_encounters",
    )
}

fn encounter_bytes(key: &str) -> usize {
    key.len() + size_of::<(String, f64)>()
}

impl Openings<AuthoredRows> {
    fn new_capture(clock: &Clock) -> Self {
        Self {
            authored: None,
            focus: None,
            available: HashMap::new(),
            priority_available: HashMap::new(),
            lifecycles: HashMap::new(),
            schedule_held: HashSet::new(),
            priority_generation: clock.priority,
            rebuild_reserve: if clock.priority == 0 { 0 } else { priority::PREFIX_WINDOW_BYTES },
            introduced: HashSet::new(),
            pinned: HashSet::new(),
            limit: 0,
            saved_order: HashMap::new(),
            encounters: HashMap::new(),
        }
    }

    fn credit_saved_order(&mut self, bytes: usize) {
        if let Some(rows) = &mut self.authored {
            rows.rank_reserve = rows.rank_reserve.saturating_sub(bytes);
        }
    }

    // Account for max(saved ordinal map, complete current ordinal map) even
    // when personal evidence arrives first. Never spend this reservation on
    // mandatory eligibility, priority proofs or actual saved-rank capture.
    fn score_capacity(&self, used: usize) -> usize {
        let cap = CAPTURE_BYTES;
        #[cfg(test)]
        let cap = ENCOUNTER_TEST_CAP.get().unwrap_or(cap).min(cap);
        let reserve = self.authored.as_ref().map_or(0, |rows| rows.rank_reserve);
        // A rebuild also retains membership and a priority proof. Hold the
        // same room on ordinary captures, solely for optional score admission.
        cap.saturating_sub(used).saturating_sub(reserve).saturating_sub(self.rebuild_reserve)
    }

    async fn capture_scores(
        &mut self, db: &Connection, day: &Day, bytes: &mut usize, stopped: &impl AsyncFn() -> bool,
    ) -> Result<()> {
        let mut cursor = 0;
        loop {
            match self.resume_scores(db, day, bytes, &mut cursor, stopped).await {
                Err(error) if interrupted(&error) => ensure!(!stopped().await, OpeningProjectionExpired),
                result => { ensure!(result?, OpeningProjectionExpired); return Ok(()); }
            }
        }
    }

    // Only spare capacity may be used by the optional ranking. Never keep
    // part of a day, even if an earlier page fit before a worker yield.
    async fn resume_scores(
        &mut self, db: &Connection, day: &Day, bytes: &mut usize, cursor: &mut usize,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<bool> {
        if self.focus.is_some() || day.mode != "maia" {
            return Ok(true);
        }
        let keys = &self.authored.as_ref().expect("ordinary opening projection").keys;
        while *cursor < keys.len() {
            if stopped().await {
                return Ok(false);
            }
            let end = (*cursor + BATCH).min(keys.len());
            let page = serde_json::to_string(&keys[*cursor..end])?;
            let mut scores = published_encounters(db)?;
            let batch = scores.query_map((&day.key, &page), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            // Charge only after the entire page has returned. An interrupted
            // resumable query must not charge its retry twice.
            let retained = batch.iter().map(|(key, _)| encounter_bytes(key)).sum::<usize>();
            if retained > self.score_capacity(*bytes) {
                *bytes -= self.encounters.keys().map(|key| encounter_bytes(key)).sum::<usize>();
                self.encounters = HashMap::new();
                *cursor = keys.len();
                break;
            }
            *bytes += retained;
            self.encounters.extend(batch);
            *cursor = end;
        }
        Ok(true)
    }

    fn read_member_page(
        &mut self,
        db: &Connection,
        day: &Day,
        members: &[&String],
        focused: &HashSet<&str>,
        scoped: bool,
        priority: bool,
        manual_rebuild: bool,
        bytes: &mut usize,
    ) -> Result<()> {
        let mut stmt = db.prepare_cached("SELECT p.card_id,p.availability_version,p.schedule_version,
                p.due_at IS NOT NULL,p.reserved,coalesce(n.committed,0),
                EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id AND q.availability=p.availability_version)
                    OR EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=p.card_id AND q.availability=p.availability_version),
                NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
            FROM json_each(?2) member CROSS JOIN prepared_queue p ON p.card_id=member.value LEFT JOIN daily_new n ON n.day=?1 AND n.generation=0 AND n.card_id=p.card_id AND n.committed=1
            WHERE p.kind='opening' AND p.active=1
              AND EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id)")?;
        let page = serde_json::to_string(members)?;
        let rows = stmt.query_map((&day.key, &page), |row| {
            Ok((
                row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?, row.get::<_, bool>(4)?, row.get::<_, bool>(5)?,
                row.get::<_, bool>(6)?, row.get::<_, bool>(7)?,
            ))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        for (card, availability, schedule, learned, reserved, committed, active, eligible) in rows {
            let membership = 3 * (card.len() + size_of::<(String, i64)>());
            if scoped || manual_rebuild {
                *bytes += membership;
                ensure!(*bytes <= CAPTURE_BYTES, Preparing);
            } else {
                self.rebuild_reserve += membership;
            }
            if learned {
                self.introduced.insert(card.clone());
            }
            if !learned && active {
                self.pinned.insert(card.clone());
            }
            if priority {
                *bytes += 3 * (card.len() + size_of::<String>() + size_of::<i64>());
                ensure!(*bytes <= CAPTURE_BYTES, Preparing);
                self.lifecycles.insert(card.clone(), availability);
                if !learned && schedule > day.high_water {
                    self.schedule_held.insert(card.clone());
                }
            }
            if eligible && schedule <= day.high_water && !learned && !reserved && !committed && !active
            {
                if availability <= day.high_water || focused.contains(card.as_str()) || manual_rebuild {
                    self.available.insert(card.clone(), availability);
                }
                if priority {
                    self.priority_available.insert(card, availability);
                }
            }
        }
        Ok(())
    }
}

async fn order_focus_cards(
    cards: &mut Vec<focus::FocusCard>,
    order: &HashMap<String, usize>,
    stopped: impl AsyncFn() -> bool,
) -> Result<()> {
    let mut ranked = BTreeMap::new();
    for card in cards.drain(..) {
        ensure!(!stopped().await, OpeningProjectionExpired);
        let rank = order.get(&card.card).copied().unwrap_or(usize::MAX);
        ranked.insert((rank, card.card), card.teachable);
    }
    for ((_, card), teachable) in ranked {
        ensure!(!stopped().await, OpeningProjectionExpired);
        cards.push(focus::FocusCard { card, teachable });
    }
    Ok(())
}

fn saved_opening_order(
    db: &Connection,
    day: &Day,
    clock: &Clock,
    scope: Option<&focus::Scope>,
    budget: usize,
) -> Result<HashMap<String, usize>> {
    daily_plan::complete_inline(capture_saved_order(db, day, clock, scope, budget, false, async || false))
}

async fn capture_saved_order(
    db: &Connection,
    day: &Day,
    clock: &Clock,
    scope: Option<&focus::Scope>,
    budget: usize,
    manual_rebuild: bool,
    stopped: impl AsyncFn() -> bool,
) -> Result<HashMap<String, usize>> {
    let mut saved_order = HashMap::new();
    let Some(previous) = saved_rank_day(db, day, clock)? else {
        return Ok(saved_order);
    };
    let mut bytes = 0;
    let mut after = String::new();
    let mut insert = |key: String, ordinal: usize| -> Result<()> {
        bytes += ordinal_bytes(&key);
        ensure!(bytes <= budget, Preparing);
        saved_order.insert(key, ordinal);
        Ok(())
    };
    if let Some(scope) = scope {
        let mut rank = db.prepare_cached(
            "SELECT ordinal FROM daily_opening_order WHERE (day,card_id)=(?1,?2)",
        )?;
        loop {
            ensure!(!stopped().await, OpeningProjectionExpired);
            let page = crate::opening_catalog::daily_reads::scope_cards_after(
                db, &scope.repertoire, &scope.color, &after,
            )?;
            if page.is_empty() {
                break;
            }
            for (key, published) in page {
                after = key.clone();
                if published
                    && let Some(ordinal) = rank.query_row((previous, &key), |row| row.get(0)).optional()?
                {
                    insert(key, ordinal)?;
                }
            }
        }
    } else {
        loop {
            ensure!(!stopped().await, OpeningProjectionExpired);
            let page = if manual_rebuild {
                resume_rebuild_read(|| saved_rank_page(db, previous, &after), &stopped).await?
            } else {
                saved_rank_page(db, previous, &after)?
            };
            let exhausted = page.len() < BATCH;
            for (key, ordinal) in page {
                after = key.clone();
                insert(key, ordinal)?;
            }
            if exhausted {
                break;
            }
        }
    }
    Ok(saved_order)
}

fn saved_rank_day<'a>(db: &Connection, day: &Day, clock: &'a Clock) -> Result<Option<&'a str>> {
    let Some(previous) = clock.last_order.as_ref().filter(|_| day.mode == "maia") else {
        return Ok(None);
    };
    let matches_profile: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM daily_day WHERE day=?1 AND order_profile=?2)",
        (previous, daily_forecast::PROFILE),
        |row| row.get(0),
    )?;
    Ok(matches_profile.then_some(previous.as_str()))
}

fn saved_rank_page(db: &Connection, previous: &str, after: &str) -> Result<Vec<(String, usize)>> {
    let mut query = db.prepare_cached(
        "SELECT card_id,ordinal FROM daily_opening_order
         WHERE day=?1 AND card_id>?2 ORDER BY card_id LIMIT ?3",
    )?;
    Ok(query.query_map((previous, after, BATCH), |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn order_openings(
    mut ordered: Vec<String>,
    saved_order: &HashMap<String, usize>,
    scores: Option<&Response>,
) -> Vec<String> {
    ordered.sort_unstable_by(|a, b| {
        let score = |key: &str| match scores.and_then(|batch| batch.scores.get(key)) {
            Some(Score::Estimated { probability }) => *probability,
            _ => -1.0,
        };
        score(b)
            .total_cmp(&score(a))
            .then_with(|| {
                saved_order
                    .get(a)
                    .unwrap_or(&usize::MAX)
                    .cmp(saved_order.get(b).unwrap_or(&usize::MAX))
            })
            .then_with(|| a.cmp(b))
    });
    ordered
}

impl Openings {
    fn source(&self, day: &Day) -> &'static str {
        if day.fresh
            && self
                .focus
                .as_ref()
                .is_none_or(|(scope, _)| scope.line.is_none())
        {
            "maia"
        } else if self.saved_order.is_empty() {
            "standard"
        } else {
            "saved"
        }
    }

    async fn saved_order_resumable(&self, stopped: impl AsyncFn() -> bool) -> Option<Vec<String>> {
        let mut ordered = std::collections::BTreeSet::new();
        if self.focus.is_some() {
            return Some(Vec::new());
        }
        for card in &self
            .authored
            .as_ref()
            .expect("ordinary opening projection")
            .keys
        {
            if stopped().await {
                return None;
            }
            ordered.insert((
                self.saved_order.get(card).copied().unwrap_or(usize::MAX),
                card,
            ));
        }
        let mut cards = Vec::with_capacity(ordered.len());
        for (_, card) in ordered {
            if stopped().await {
                return None;
            }
            cards.push(card.clone());
        }
        Some(cards)
    }

    #[cfg(test)]
    fn ordered(&self, scores: Option<&Response>) -> Vec<String> {
        order_openings(
            self.authored
                .as_ref()
                .map_or_else(Vec::new, |rows| rows.keys.clone()),
            &self.saved_order,
            scores,
        )
    }

    #[cfg(test)]
    fn draft(&self, version: i64, ordered: &[String], source: &'static str) -> Draft {
        self.draft_with_priority(version, ordered, source, &[])
    }

    #[cfg(test)]
    fn draft_with_priority(
        &self,
        version: i64,
        ordered: &[String],
        source: &'static str,
        prefix: &[crate::opening_priority::Proof],
    ) -> Draft {
        self.draft_until(version, ordered, source, prefix, || false)
            .expect("unbounded draft")
    }

    fn draft_until(
        &self,
        version: i64,
        ordered: &[String],
        source: &'static str,
        prefix: &[crate::opening_priority::Proof],
        expired: impl Fn() -> bool,
    ) -> Option<Draft> {
        daily_plan::complete_inline(self.draft_resumable(version, ordered, source, prefix, async || expired()))
    }

    async fn draft_resumable(
        &self,
        version: i64,
        ordered: &[String],
        source: &'static str,
        prefix: &[crate::opening_priority::Proof],
        expired: impl AsyncFn() -> bool,
    ) -> Option<Draft> {
        let mut candidates = Vec::new();
        if let Some((scope, cards)) = &self.focus {
            let mut preceding = Vec::new();
            let members: HashSet<_> = cards.iter().map(|entry| &entry.card).collect();
            for entry in cards {
                let card = &entry.card;
                if expired().await {
                    return None;
                }
                if entry.teachable && self.available.contains_key(card) {
                    let prerequisites = if scope.line.is_some() {
                        Prerequisites::Routes(vec![preceding.clone()])
                    } else {
                        match self
                            .authored
                            .as_ref()
                            .expect("repertoire projection")
                            .projection
                            .prerequisites
                            .get(card)
                            .cloned()
                        {
                            Some(Prerequisites::Routes(mut routes)) => {
                                routes.retain(|parents| {
                                    parents.iter().all(|parent| {
                                        members.contains(parent) || self.introduced.contains(parent)
                                    })
                                });
                                Prerequisites::Routes(routes)
                            }
                            Some(other) => other,
                            None => Prerequisites::Unknown,
                        }
                    };
                    candidates.push(Candidate {
                        card: card.clone(),
                        prerequisites,
                    });
                }
                if scope.line.is_some() && !self.introduced.contains(card) {
                    if !entry.teachable
                        || !self.available.contains_key(card) && !self.pinned.contains(card)
                    {
                        break;
                    }
                    preceding.push(card.clone());
                }
            }
        } else {
            let priority_ids: HashSet<_> = prefix.iter().map(|proof| proof.card.as_str()).collect();
            candidates.extend(prefix.iter().map(|proof| Candidate {
                card: proof.card.clone(),
                prerequisites: Prerequisites::Routes(vec![proof.parents.clone()]),
            }));
            // Apply the same personal order to fresh Maia delivery, saved ranks,
            // rebuild and Add New, without reordering the explicit priority prefix.
            let personal = daily_plan::encounter_order(ordered, &self.encounters, &expired).await?;
            for card in personal.iter() {
                if expired().await {
                    return None;
                }
                if self.available.contains_key(card) && !priority_ids.contains(card.as_str()) {
                    candidates.push(Candidate {
                        card: card.clone(),
                        prerequisites: self
                            .authored
                            .as_ref()
                            .expect("ordinary opening projection")
                            .projection
                            .prerequisites
                            .get(card)
                            .cloned()
                            .unwrap_or(Prerequisites::Unknown),
                    });
                }
            }
        }
        let selected = daily_plan::pick_resumable(
            &candidates,
            &self.introduced,
            &self.pinned,
            self.limit,
            expired,
        ).await?
        .into_iter()
        .map(|selection| {
            let availability = self
                .available
                .get(&selection.card)
                .or_else(|| self.priority_available.get(&selection.card))
                .copied()
                .expect("published opening selection is available");
            (selection, availability)
        })
        .collect();
        Some(Draft {
            selected,
            kind: "opening",
            version,
            source,
            priority: self.priority_generation,
            staged: None,
        })
    }
}

/// Small lane replacement (at most 20 old + 20 new rows). A reservation or
/// accepted parent during preparation wins and the local planner tries again.
fn activate_new(db: &mut Connection, day: &Day, draft: &Draft) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    publish_slots(&tx, day, draft)?;
    tx.commit()?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Preparation<'a> {
    Required(&'a Writer, &'a tokio::sync::watch::Receiver<bool>),
    Forecast(&'a Writer, Option<&'a tokio::sync::watch::Receiver<bool>>),
}

impl Preparation<'_> {
    fn shutdown(&self) -> Option<&tokio::sync::watch::Receiver<bool>> {
        match self {
            Self::Required(_, stop) => Some(stop),
            Self::Forecast(_, stop) => *stop,
        }
    }

    fn stopped(self, deadline: Instant) -> bool {
        Instant::now() >= deadline || self.shutdown().is_some_and(|stop| *stop.borrow())
    }

    fn write<T: Send + 'static>(
        self,
        deadline: Instant,
        apply: impl FnMut(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        #[cfg(test)]
        let apply = tests::guard_scheduler_write(apply);
        match self {
            Self::Required(writer, stop) => writer.recovery_until(deadline, stop, apply),
            Self::Forecast(writer, stop) => forecast::write(writer, deadline, stop, apply),
        }
    }

    async fn write_resumable<T: Send + 'static>(
        self,
        deadline: Instant,
        apply: impl FnMut(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        #[cfg(test)]
        let apply = tests::guard_scheduler_write(apply);
        match self {
            Self::Required(writer, stop) => writer.required_async(deadline, stop, apply).await,
            Self::Forecast(writer, stop) => forecast::write(writer, deadline, stop, apply),
        }
    }

}

fn stage_allocation(day_key: String, kind: &'static str) -> impl FnMut(&mut Connection) -> Result<i64> {
    move |db| {
        let tx = db.transaction_with_behavior(Immediate)?;
        let generation: i64 = tx.query_row(
            "UPDATE daily_clock SET new_generation=new_generation+1 RETURNING new_generation",
            [],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO daily_new_stage VALUES(?1,?2,?3,?4)",
            (generation, &day_key, kind, Utc::now().timestamp() + 120),
        )?;
        tx.commit()?;
        Ok(generation)
    }
}


async fn stage_write<T: Send + 'static>(
    preparation: Preparation<'_>,
    resumable: bool,
    deadline: Instant,
    apply: impl FnMut(&mut Connection) -> Result<T> + Send + 'static,
) -> Result<T> {
    if resumable {
        preparation.write_resumable(deadline, apply).await
    } else {
        preparation.write(deadline, apply)
    }
}

fn stage_new(
    preparation: Preparation<'_>,
    day: &Day,
    draft: &mut Draft,
    deadline: Instant,
) -> Result<()> {
    daily_plan::complete_inline(stage_new_resumable(preparation, day, draft, deadline, false))
}

async fn stage_new_resumable(
    preparation: Preparation<'_>,
    day: &Day,
    draft: &mut Draft,
    deadline: Instant,
    resumable: bool,
) -> Result<()> {
    let kind = draft.kind;
    let generation = stage_write(preparation, resumable, deadline, stage_allocation(day.key.clone(), kind)).await?;
    // Each slot also updates its generation's count row.
    for (batch, rows) in draft.selected.chunks(BATCH).enumerate() {
        let rows = rows.to_vec();
        let day = day.key.clone();
        stage_write(preparation, resumable, deadline, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            insert_slots(&tx, &day, kind, generation, batch * BATCH, &rows)?;
            tx.commit()?;
            Ok(())
        }).await?;
    }
    if kind == "opening" {
        let mut dependencies = draft.selected.iter().flat_map(|(child, _)| {
            child
                .waiting_on
                .iter()
                .map(move |parent| (parent, &child.card))
        });
        loop {
            let batch: Vec<_> = dependencies
                .by_ref()
                .take(BATCH)
                .map(|(parent, child)| (parent.clone(), child.clone()))
                .collect();
            if batch.is_empty() {
                break;
            }
            stage_write(preparation, resumable, deadline, move |db| {
                let tx = db.transaction_with_behavior(Immediate)?;
                let mut insert =
                    tx.prepare_cached("INSERT INTO daily_new_parent VALUES(?1,?2,?3)")?;
                for (parent, child) in &batch {
                    insert.execute((generation, parent, child))?;
                }
                drop(insert);
                tx.commit()?;
                Ok(())
            }).await?;
        }
    }
    draft.staged = Some(generation);
    Ok(())
}

fn insert_slots(
    tx: &Connection,
    day: &str,
    kind: &str,
    generation: i64,
    offset: usize,
    rows: &[(Selection, i64)],
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO daily_new
         SELECT ?1,?2,?3,?4,?5,?6,?7,0,?8 FROM prepared_queue p
         WHERE p.card_id=?2 AND p.active=1 AND p.reserved=0
           AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
           AND p.due_at IS NULL AND p.tactic_source IS NULL AND p.availability_version=?5
           AND p.tactic_hold_until IS NOT '~~' AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))",
    )?;
    for (index, (choice, availability)) in rows.iter().enumerate() {
        stmt.execute(params![
            day,
            choice.card,
            kind,
            offset + index,
            availability,
            serde_json::to_string(&choice.waiting_on)?,
            choice.waiting_on.len(),
            generation
        ])?;
    }
    Ok(())
}

fn draft_current(tx: &Connection, day: &Day, draft: &Draft) -> Result<bool> {
    let clock = clock(tx)?;
    let opening = draft.kind == "opening";
    let version = if opening {
        clock.openings
    } else {
        clock.tactics
    };
    let current = self::day(tx, &day.key)?;
    Ok(version == draft.version
        && (opening || !tactics_paused(tx)?)
        && clock.current_day.as_ref() == Some(&day.key)
        && current.as_ref().is_some_and(|current| {
            current.commitments == day.commitments
                && current.head(draft.kind) == day.head(draft.kind)
                && if opening {
                    current.fresh == day.fresh && current.opening_paused == day.opening_paused
                } else {
                    current.tactic_first_grades == day.tactic_first_grades
                        && current.tactic_limit == day.tactic_limit
                }
        })
        && (!opening || draft.priority == clock.priority))
}

fn staged_slot_count(tx: &Connection, generation: i64, now: i64) -> Result<Option<usize>> {
    Ok(tx.query_row(
        "SELECT coalesce((SELECT total FROM daily_new_size
         WHERE day=s.day AND kind=s.kind AND generation=s.generation),0)
         FROM daily_new_stage s WHERE generation=?1 AND expires>?2",
        (generation, now), |row| row.get(0),
    ).optional()?)
}

fn publish_slots(tx: &Connection, day: &Day, draft: &Draft) -> Result<bool> {
    publish_slot_count(tx, day, draft, draft.selected.len())
}

fn publish_slot_count(tx: &Connection, day: &Day, draft: &Draft, expected: usize) -> Result<bool> {
    if !draft_current(tx, day, draft)? {
        return Ok(false);
    }
    let opening = draft.kind == "opening";
    let head = day.head(draft.kind);
    if let Some(generation) = draft.staged
        && staged_slot_count(tx, generation, Utc::now().timestamp())? != Some(expected)
    {
        return Ok(false);
    }
    // Generation zero also holds charged cards. Retire its bounded
    // uncommitted rows before switching so later charges can occupy those keys.
    if draft.staged.is_none() || head == 0 {
        ensure!(
            lane_size(tx, day, draft.kind)?.0 <= INLINE_NEW_SLOTS as i64,
            "Large introduction plans require staging"
        );
        tx.execute(
            "DELETE FROM daily_new WHERE day=?1 AND kind=?2 AND generation=?3 AND committed=0",
            (&day.key, draft.kind, head),
        )?;
    }
    let next_head = if let Some(generation) = draft.staged {
        tx.execute(
            "UPDATE daily_new_stage SET expires=CASE generation WHEN ?1 THEN NULL ELSE ?3 END
             WHERE generation IN (?1,?2)",
            (generation, head, Utc::now().timestamp()),
        )?;
        generation
    } else {
        ensure!(
            draft.selected.len() <= INLINE_NEW_SLOTS,
            "Large introduction plans require staging"
        );
        insert_slots(tx, &day.key, draft.kind, head, 0, &draft.selected)?;
        head
    };
    if opening {
        tx.execute(
            "UPDATE daily_day SET openings_version=?2,opening_order=?3,opening_new_head=?4 WHERE day=?1",
            (&day.key, draft.version, draft.source, next_head),
        )?;
    } else {
        tx.execute(
            "UPDATE daily_day SET tactics_version=?2,tactic_new_head=?3 WHERE day=?1",
            (&day.key, draft.version, next_head),
        )?;
    }
    Ok(true)
}

async fn stage_if_needed(
    preparation: Preparation<'_>,
    day: &Day,
    draft: &mut Draft,
    deadline: Instant,
    resumable: bool,
) -> Result<()> {
    let limit = if draft.kind == "opening" {
        day.opening_limit
    } else {
        day.tactic_limit
    };
    if limit > INLINE_NEW_SLOTS || day.head(draft.kind) != 0 {
        stage_new_resumable(preparation, day, draft, deadline, resumable).await?;
    }
    Ok(())
}

/// Idle turns share a reader. An active capture owns its connection through
/// any yield and never lends an open snapshot to another lane.
struct PreparationReader<'a> {
    db: Option<Connection>,
    idle: Option<&'a RefCell<Option<Connection>>>,
}

impl std::ops::Deref for PreparationReader<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.db.as_ref().expect("reader is held until drop")
    }
}

impl Drop for PreparationReader<'_> {
    fn drop(&mut self) {
        if let Some(idle) = self.idle
            && let Some(db) = self.db.take()
            && db.is_autocommit()
        {
            db.progress_handler(0, None::<fn() -> bool>);
            idle.replace(Some(db));
        }
    }
}

fn preparation_read<'a>(
    path: &Path,
    deadline: Instant,
    stop: Option<&tokio::sync::watch::Receiver<bool>>,
    quantum: &'a Quantum,
) -> Result<PreparationReader<'a>> {
    ensure!(
        Instant::now() < deadline && !stop.is_some_and(|stop| *stop.borrow()),
        crate::writer::Unavailable
    );
    let idle = Some(&quantum.idle_reader);
    // SQLite authorizes when a statement is prepared. Keep real guard runs
    // on fresh connections with the exact lane's authorizer.
    #[cfg(test)]
    let idle = idle.filter(|_| !tests::has_worker_read_guard());
    let db = match idle.and_then(RefCell::take) {
        Some(db) => db,
        None => capture_before(path, deadline, stop)?,
    };
    quantum.limit_sql(&db, deadline, stop);
    Ok(PreparationReader { db: Some(db), idle })
}

fn capture_before(
    path: &Path,
    limit: Instant,
    stop: Option<&tokio::sync::watch::Receiver<bool>>,
) -> Result<Connection> {
    let deadline = limit.min(Instant::now() + READ_BUDGET);
    ensure!(
        Instant::now() < deadline && !stop.is_some_and(|stop| *stop.borrow()),
        crate::writer::Unavailable
    );
    let setup = db::ReadSetup {
        deadline: deadline.min(Instant::now() + Duration::from_secs(2)),
        cancelled: Arc::default(),
        steps: Arc::default(),
    };
    let shutdown = stop.cloned();
    let db = Database::read_until(path, Duration::ZERO, &setup, move || {
        shutdown.as_ref().is_some_and(|stop| *stop.borrow())
    })?;
    limit_capture(&db, deadline, stop);
    #[cfg(test)]
    tests::install_worker_read_guard(&db);
    Ok(db)
}

fn limit_capture(
    db: &Connection,
    deadline: Instant,
    stop: Option<&tokio::sync::watch::Receiver<bool>>,
) {
    let stop = stop.cloned();
    db.progress_handler(
        1000,
        Some(move || {
            Instant::now() >= deadline || stop.as_ref().is_some_and(|stop| *stop.borrow())
        }),
    );
}

#[cfg(test)]
fn stage_order(db: &mut Connection, day: &str, start: usize, keys: &[String]) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    write_rank_batch(&tx, day, start, keys)?;
    tx.commit()?;
    Ok(())
}

fn write_rank_batch(tx: &Connection, day: &str, start: usize, keys: &[String]) -> Result<()> {
    let mut stmt = tx.prepare_cached("INSERT INTO daily_opening_order VALUES(?1,?2,?3)")?;
    let mut added = 0;
    for (offset, key) in keys.iter().enumerate() {
        added += stmt.execute((day, key, start + offset))?;
    }
    drop(stmt);
    tx.execute(
        "UPDATE daily_day SET order_staged=order_staged+?2 WHERE day=?1",
        (day, added),
    )?;
    Ok(())
}

fn prune_new_stages(db: &mut Connection, day: &str, now: i64) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let retired = tx
        .query_row(
            "SELECT generation,day,kind FROM daily_new_stage
           WHERE expires<=?2 AND generation IS NOT (SELECT prefix_generation FROM opening_priority_projection)
         UNION ALL SELECT generation,day,kind FROM daily_new_stage
           WHERE day<date(?1,'-1 day') AND expires IS NULL
             AND generation IS NOT (SELECT prefix_generation FROM opening_priority_projection)
         LIMIT 1",
            (day, now),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    if let Some((generation, day, kind)) = retired {
        let deleted = tx.execute(
            "DELETE FROM daily_new WHERE rowid IN (SELECT rowid FROM daily_new
             WHERE day=?1 AND kind=?2 AND generation=?3 AND committed=0 LIMIT 32)",
            (&day, &kind, generation),
        )?;
        let chunks = tx.execute(
            "DELETE FROM daily_new_prefix WHERE (generation,ordinal) IN
             (SELECT generation,ordinal FROM daily_new_prefix WHERE generation=?1 LIMIT 16)",
            [generation],
        )?;
        let dependencies = tx.execute(
            "DELETE FROM daily_new_parent WHERE (generation,parent,child) IN
             (SELECT generation,parent,child FROM daily_new_parent WHERE generation=?1 LIMIT 16)",
            [generation],
        )?;
        let unlocks = tx.execute(
            "DELETE FROM daily_new_unlock WHERE (generation,parent) IN
             (SELECT generation,parent FROM daily_new_unlock WHERE generation=?1 LIMIT 16)",
            [generation],
        )?;
        if deleted < 32 && chunks < 16 && dependencies < 16 && unlocks < 16 {
            tx.execute(
                "DELETE FROM daily_new_size WHERE day=?1 AND kind=?2 AND generation=?3",
                (&day, &kind, generation),
            )?;
            tx.execute(
                "DELETE FROM daily_new_stage WHERE generation=?1",
                [generation],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn prune(db: &Connection, day: &str, after_day: Option<&str>) -> Result<Option<String>> {
    // Reservation clears interrupted builds before allocating a new generation.
    // Periodic cleanup can retire generations below the published head.
    db.execute(
        "DELETE FROM daily_due WHERE rowid IN (
            SELECT rowid FROM daily_due WHERE day<date(?1,'-1 day')
            UNION ALL
            SELECT rowid FROM daily_due WHERE day=?1
                AND generation<(SELECT due_head FROM daily_day WHERE day=?1)
            LIMIT 24)",
        [day],
    )?;

    let last_order_day: Option<String> = db.query_row(
        "SELECT last_order_day FROM daily_clock WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    // Exclude the saved fallback from both index ranges before walking rows.
    db.execute(
        "DELETE FROM daily_opening_order WHERE rowid IN (
            SELECT rowid FROM daily_opening_order
                WHERE day<min(date(?1,'-1 day'),coalesce(?2,date(?1,'-1 day')))
            UNION ALL
            SELECT rowid FROM daily_opening_order WHERE day>?2 AND day<date(?1,'-1 day')
            LIMIT 24)",
        (day, last_order_day),
    )?;
    db.execute(
        "DELETE FROM daily_new WHERE rowid IN (SELECT rowid FROM daily_new
       WHERE day<date(?1,'-1 day') LIMIT 12)",
        [day],
    )?;
    db.execute(
        "DELETE FROM daily_new_size WHERE (day,kind,generation) IN (
         SELECT s.day,s.kind,s.generation FROM daily_new_size s JOIN daily_day d ON s.day=d.day
         WHERE s.day<date(?1,'-1 day') AND s.total=0 LIMIT 8)",
        [day],
    )?;
    prune_old_days(db, day, after_day)
}

fn prune_old_days(db: &Connection, day: &str, after: Option<&str>) -> Result<Option<String>> {
    const PAGE: usize = 16;
    // Page before checking children so an arbitrarily long retained history
    // cannot turn a zero-delete cleanup into a writer-wide scan.
    let days = {
        let mut query = db.prepare_cached(
            "SELECT day FROM daily_day WHERE day>?1 AND day<date(?2,'-1 day')
             ORDER BY day LIMIT ?3",
        )?;
        query
            .query_map((after.unwrap_or_default(), day, PAGE), |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut delete = db.prepare_cached(
        "DELETE FROM daily_day WHERE day=?1
           AND day IS NOT (SELECT current_day FROM daily_clock)
           AND day IS NOT (SELECT last_order_day FROM daily_clock)
           AND NOT EXISTS(SELECT 1 FROM daily_new WHERE day=?1)
           AND NOT EXISTS(SELECT 1 FROM daily_due WHERE day=?1)
           AND NOT EXISTS(SELECT 1 FROM daily_due_size WHERE day=?1)
           AND NOT EXISTS(SELECT 1 FROM daily_opening_order WHERE day=?1)
           AND NOT EXISTS(SELECT 1 FROM daily_new_size WHERE day=?1)
           AND NOT EXISTS(SELECT 1 FROM daily_new_stage WHERE day=?1)",
    )?;
    for candidate in &days {
        delete.execute([candidate])?;
    }
    Ok(if days.len() == PAGE { days.into_iter().last() } else { None })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    Day,
    Due,
    Tactics,
    Openings,
    AddNew,
    TacticAddNew,
    Order,
    Rebuild,
    GameOpening,
    OpeningCorrectionCount,
    Cleanup,
}

#[cfg(test)]
fn turn(
    path: &Path,
    writer: &Writer,
    now: i64,
    lane: Lane,
    priority: &mut Option<priority::Work>,
) -> Result<bool> {
    let (_running, stop) = tokio::sync::watch::channel(false);
    let active = RefCell::new(priority.take());
    let old_day_after = RefCell::new(None);
    let quantum = Quantum::default();
    let game_retry = std::cell::Cell::new(Duration::from_secs(1));
    let result = {
        let mut work = std::pin::pin!(turn_controlled(
            path,
            Preparation::Required(writer, &stop),
            now,
            lane,
            &active,
            &old_day_after,
            &quantum,
            &game_retry,
        ));
        loop {
            match work.as_mut().poll(&mut PollContext::from_waker(Waker::noop())) {
                Poll::Ready(result) => break result,
                Poll::Pending => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    };
    *priority = active.into_inner();
    result
}

async fn turn_controlled(
    path: &Path,
    preparation: Preparation<'_>,
    now: i64,
    lane: Lane,
    priority: &RefCell<Option<priority::Work>>,
    old_day_after: &RefCell<Option<String>>,
    quantum: &Quantum,
    game_retry: &std::cell::Cell<Duration>,
) -> Result<bool> {
    let key = day_at(now)?;
    if matches!(lane, Lane::GameOpening) {
        let Preparation::Required(writer, stop) = preparation else {
            anyhow::bail!("Game opening preparation requires the local worker");
        };
        let outcome = game_openings::turn(path, writer, stop, key, quantum).await?;
        game_retry.set(Duration::from_secs(if outcome == game_openings::Outcome::NoOffer {
            60
        } else {
            1
        }));
        return Ok(outcome == game_openings::Outcome::Offered);
    }
    if matches!(lane, Lane::OpeningCorrectionCount) {
        let Preparation::Required(writer, stop) = preparation else {
            anyhow::bail!("Opening correction counts require the local Queue worker");
        };
        return game_openings::correction_count::turn(path, writer, stop, &quantum.correction_cursor, quantum).await;
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    let read_budget = READ_BUDGET;
    #[cfg(test)]
    let read_budget = if matches!(lane, Lane::Openings) {
        crate::opening_priority::PRIORITY_TEST_BUDGET.with(|budget| budget.get().unwrap_or(read_budget))
    } else {
        read_budget
    };
    let read_deadline = Instant::now() + read_budget;
    if matches!(lane, Lane::Cleanup) {
        reclaim_preparation(preparation, key, now, old_day_after).await;
        return Ok(false);
    }
    let read = preparation_read(path, read_deadline, preparation.shutdown(), quantum)?;
    match lane {
        Lane::AddNew => return add_new::turn(&read, preparation, now, add_new::Kind::Opening, quantum).await,
        Lane::TacticAddNew => return add_new::turn(&read, preparation, now, add_new::Kind::Tactic, quantum).await,
        _ => {}
    }
    if matches!(lane, Lane::Rebuild) {
        return rebuild::turn(path, &read, preparation, now, quantum).await;
    }
    if matches!(lane, Lane::Order) {
        return order::prepare(&read, preparation, &key, read_deadline, deadline, quantum).await;
    }
    let tx = read.unchecked_transaction()?;
    let clock = clock(&tx)?;
    if matches!(lane, Lane::Day) {
        if clock.current_day.as_ref() == Some(&key) {
            if !tactic_holds_need_release(&tx, &key)? {
                return Ok(false);
            }
            tx.commit()?;
            preparation.write_resumable(deadline, |db| {
                release_tactic_holds(db, &day_at(Utc::now().timestamp())?)
            }).await?;
            return Ok(true);
        }
        tx.commit()?;
        preparation.write_resumable(deadline, |db| {
            let admitted_at = Utc::now().timestamp();
            open_day(db, &day_at(admitted_at)?, admitted_at)
        }).await?;
        return Ok(true);
    }
    let Some(day) = day(&tx, &key)? else {
        return Ok(false);
    };
    if clock.current_day.as_ref() != Some(&key) {
        return Ok(false);
    }
    if matches!(lane, Lane::Due)
        && (day.due_head.is_none() || day.due_coverage != Some(clock.coverage))
    {
        tx.commit()?;
        let reserve_day = key.clone();
        let Some(generation) =
            preparation.write_resumable(deadline, move |db| {
                if day_at(Utc::now().timestamp())? != reserve_day
                    || self::clock(db)?.current_day.as_deref() != Some(reserve_day.as_str())
                {
                    return Ok(None);
                }
                reserve_due_generation(db, &reserve_day)
            }).await?
        else {
            return Ok(true);
        };
        // The interrupted generation must be reclaimed before expensive
        // capture. Sample the replacement rows and their basis together.
        let snapshot = read.unchecked_transaction()?;
        let coverage = self::clock(&snapshot)?.coverage;
        let basis = DueBasis { generation, coverage };
        let Some(day) = self::day(&snapshot, &key)? else {
            return Ok(false);
        };
        if day.due_head.is_some() && day.due_coverage == Some(coverage)
            || !basis.current(&snapshot, &key, Utc::now().timestamp())?
        {
            return Ok(false);
        }
        let rows = capture_due_rows(&snapshot, &day, quantum).await?;
        snapshot.commit()?;
        for (batch, rows) in rows.chunks(BATCH).enumerate() {
            let draft = day.clone();
            let rows = rows.to_vec();
            let staged = preparation.write_resumable(deadline, move |db| {
                stage_current_due(db, &draft, basis, batch * BATCH, &rows, Utc::now().timestamp())
            }).await?;
            if !staged {
                return Ok(false);
            }
        }
        return order::replace_due(path, preparation, key, generation, coverage, deadline, quantum).await;
    }
    if matches!(lane, Lane::Tactics) {
        if day.tactics == Some(clock.tactics) || tactics_paused(&tx)? {
            quantum.tactic_build.take();
            return Ok(false);
        }
        let limit = day.tactic_limit.saturating_sub(charged(&tx, &day, "tactic")?);
        if let TacticPreparation::Complete { draft, count } = prepare_tactic_page(
            tx, preparation, &day, clock.tactics, limit, None, deadline, &quantum.tactic_build,
        ).await? {
            preparation.write_resumable(deadline, move |db| {
                let tx = db.transaction_with_behavior(Immediate)?;
                if day_at(Utc::now().timestamp())? == day.key {
                    publish_slot_count(&tx, &day, &draft, count)?;
                }
                tx.commit()?;
                Ok(())
            }).await?;
            quantum.tactic_build.take();
        }
        return Ok(true);
    }
    if matches!(lane, Lane::Openings)
        && day.openings_ready(&clock)
        && let Some(parent) = pending_unlock(&tx, day.opening_head)?
    {
        tx.commit()?;
        preparation.write_resumable(deadline, move |db| {
            drain_unlock(db, &day.key, day.opening_head, &parent)
        }).await?;
        return Ok(true);
    }
    if matches!(lane, Lane::Openings)
        && day.opening_head == 0
        && !day.openings_ready(&clock)
        && generation_zero_overflow(&tx, &day.key)?
    {
        tx.commit()?;
        preparation.write_resumable(deadline, move |db| trim_dirty_generation_zero(db, &day.key)).await?;
        return Ok(true);
    }
    if matches!(lane, Lane::Openings) && (clock.priority != 0 || !day.openings_ready(&clock)) {
        let scope = focus::scope(&tx, &key)?;
        if clock.priority != 0 && scope.is_none() {
            return priority::turn(&read, tx, preparation, day, clock, &mut priority.borrow_mut(), read_deadline, quantum).await;
        }
        if !day.openings_ready(&clock) {
            if day.opening_limit > 0 || has_unseen_opening_commitment(&tx)? {
                return priority::turn_ordinary(tx, preparation, day, clock, scope, &mut priority.borrow_mut(), read_deadline, quantum).await;
            }
            let mut draft = Draft {
                selected: Vec::new(),
                kind: "opening",
                version: clock.openings,
                priority: clock.priority,
                staged: None,
                source: "standard",
            };
            tx.commit()?;
            stage_if_needed(preparation, &day, &mut draft, deadline, true).await?;
            preparation.write_resumable(deadline, move |db| activate_new(db, &day, &draft)).await?;
            *priority.borrow_mut() = None;
            return Ok(true);
        }
    }
    if matches!(lane, Lane::Openings) {
        *priority.borrow_mut() = None;
    }
    Ok(false)
}

async fn reclaim_preparation(
    preparation: Preparation<'_>,
    day: String,
    now: i64,
    old_day_after: &RefCell<Option<String>>,
) {
    let stage_day = day.clone();
    let deferred_day = day.clone();
    let stage_day_for_rebuild = day.clone();
    let observe = |outcome: Result<()>| {
        if let Err(error) = outcome
            && !error.is::<crate::writer::Unavailable>()
        {
            eprintln!("Daily Study cleanup will retry: {error:#}");
        }
    };
    let deadline = || Instant::now() + Duration::from_secs(2);
    let cursor = old_day_after.borrow().clone();
    match preparation
        .write_resumable(deadline(), move |db| prune(db, &day, cursor.as_deref()))
        .await
    {
        Ok(next) => *old_day_after.borrow_mut() = next,
        Err(error) => observe(Err(error)),
    }
    observe(preparation.write_resumable(deadline(), move |db| prune_new_stages(db, &stage_day, now)).await);
    observe(preparation.write_resumable(deadline(), |db| order::prune(db)).await);
    observe(preparation.write_resumable(deadline(), move |db| order::prune_deferred(db, &deferred_day)).await);
    observe(preparation.write_resumable(deadline(), move |db| rebuild::prune(db, &stage_day_for_rebuild)).await);
}

fn interrupted(error: &anyhow::Error) -> bool {
    error.downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        == Some(rusqlite::ErrorCode::OperationInterrupted)
}

fn finish_stopping_lane(lane: Lane, error: anyhow::Error) -> Result<()> {
    if interrupted(&error)
        || error.is::<crate::writer::Unavailable>()
        || error.is::<OpeningProjectionExpired>()
        || error.is::<Preparing>()
    {
        Ok(())
    } else {
        Err(error).with_context(|| format!("Daily Study {lane:?} failed while stopping"))
    }
}

fn correction_basis_may_have_changed(action: Action, schema: &str, table: &str) -> bool {
    schema == "main" && matches!(
        (action, table),
        (Action::SQLITE_INSERT, "opening_priority") | (Action::SQLITE_UPDATE, "daily_clock")
    )
}

pub fn run(
    path: &Path,
    writer: Writer,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    type Work<'a> = Pin<Box<dyn Future<Output = Result<bool>> + 'a>>;
    writer.register_study_preparation(correction_basis_may_have_changed);
    let preparation = Preparation::Required(&writer, &shutdown);
    let priority = RefCell::new(None);
    let old_day_after = RefCell::new(None);
    let quantum = Quantum::default();
    let game_retry = std::cell::Cell::new(Duration::from_secs(1));
    let lane_order = [
        Lane::Day,
        Lane::Due,
        Lane::Tactics,
        Lane::Openings,
        Lane::AddNew,
        Lane::TacticAddNew,
        Lane::Order,
        Lane::Rebuild,
        Lane::GameOpening,
        Lane::OpeningCorrectionCount,
        Lane::Cleanup,
    ];
    let mut lanes = lane_order.map(|lane| {
        let delay = if matches!(lane, Lane::Cleanup) { Duration::from_secs(15) } else { Duration::ZERO };
        (lane, Instant::now() + delay, None::<Work<'_>>)
    });
    let mut opened = lane_order.map(|_| None);
    let mut offset = 0;
    let mut stopping_failure = None;
    let mut correction_backoff = Instant::now();
    loop {
        let now = Utc::now().timestamp();
        let mut progressed = false;
        for index in 0..lanes.len() {
            let position = (offset + index) % lanes.len();
            let (lane, retry, active) = &mut lanes[position];
            #[cfg(test)]
            if !matches!(lane, Lane::Openings) && priority::holds_unrelated_writer_submissions() {
                continue;
            }
            if active.is_none() {
                if *shutdown.borrow() {
                    continue;
                }
                let started_at = Instant::now();
                let due = if matches!(lane, Lane::OpeningCorrectionCount) {
                    started_at >= correction_backoff
                        && (writer.take_preparation_change() || started_at >= *retry)
                } else {
                    started_at >= *retry
                };
                if !due {
                    continue;
                }
                opened[position] = Some(started_at);
                *active = Some(Box::pin(turn_controlled(
                    path, preparation, now, *lane, &priority, &old_day_after, &quantum, &game_retry,
                )));
            }
            #[cfg(test)]
            let _guard = tests::guard_scheduler_lane(*lane);
            quantum.start(*lane);
            match active.as_mut().unwrap().as_mut().poll(&mut PollContext::from_waker(Waker::noop())) {
                Poll::Pending => continue,
                Poll::Ready(result) => {
                    if let Some(started) = opened[position].take() {
                        use tempo_activity_wire::{timing, Operation, Outcome};
                        timing(Operation::DailyPreparation, if result.is_ok() { Outcome::Ok } else { Outcome::Failed }, started.elapsed());
                    }
                    *active = None;
                    match result {
                        Ok(work) => {
                            progressed |= work;
                            if matches!(lane, Lane::Cleanup) {
                                *retry = Instant::now() + Duration::from_secs(15);
                            } else if matches!(lane, Lane::GameOpening) {
                                *retry = Instant::now() + game_retry.get();
                            } else if matches!(lane, Lane::Rebuild) {
                                *retry = Instant::now() + Duration::from_millis(250);
                            } else if matches!(lane, Lane::OpeningCorrectionCount) {
                                *retry = Instant::now() + quantum.correction_cursor.get()
                                    .retry_delay(Utc::now().timestamp());
                            }
                        }
                        Err(error) if *shutdown.borrow() => {
                            if let Err(error) = finish_stopping_lane(*lane, error) {
                                stopping_failure.get_or_insert(error);
                            }
                        }
                        Err(error) => {
                            let delay = if interrupted(&error)
                                || matches!(lane, Lane::Order) && error.is::<Preparing>()
                            {
                                LANE_QUANTUM
                            } else if matches!(lane, Lane::GameOpening) && error.is::<crate::writer::Unavailable>() {
                                Duration::from_secs(2)
                            } else {
                                eprintln!("Daily Study {lane:?} preparation: {error:#}");
                                Duration::from_secs(2)
                            };
                            *retry = Instant::now() + delay;
                            if matches!(lane, Lane::OpeningCorrectionCount) {
                                correction_backoff = *retry;
                            }
                        }
                    }
                }
            }
        }
        offset = (offset + 1) % lanes.len();
        let active = lanes.iter().any(|(_, _, work)| work.is_some());
        if *shutdown.borrow() && !active {
            return stopping_failure.map_or(Ok(()), Err);
        }
        if !progressed {
            std::thread::park_timeout(if active { LANE_POLL_INTERVAL } else { Duration::from_millis(250) });
        }
    }
}

#[cfg(test)]
fn prepare_test_due(db: &mut Connection, day: &Day, clock: &Clock) -> Result<()> {
    let rows = due_rows(db, day)?;
    let generation = loop {
        if let Some(generation) = reserve_due_generation(db, &day.key)? {
            break generation;
        }
    };
    for (batch, rows) in rows.chunks(BATCH).enumerate() {
        stage_due(db, day, generation, batch * BATCH, rows)?;
    }
    publish_due(db, &day.key, generation, clock.coverage)
}

// Historical fixtures can use current Queue code to seed durable rows or read
// predecessor state. Supply the schema 104 default on that connection only.
#[cfg(test)]
pub(crate) fn with_predecessor_queue_preferences<T>(
    db: &mut Connection,
    operation: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    const DAILY_TACTIC_PAUSE_SCHEMA: i32 = 104;
    let needs_fixture = match db.prepare("SELECT tactics_paused FROM new_opening_settings LIMIT 0") {
        Ok(_) => false,
        Err(rusqlite::Error::SqlInputError { msg, .. }
            | rusqlite::Error::SqliteFailure(_, Some(msg)))
            if msg.starts_with("no such column: tactics_paused") =>
        {
            Database::version(db)? < DAILY_TACTIC_PAUSE_SCHEMA
        }
        Err(error) => return Err(error.into()),
    };
    if !needs_fixture {
        return operation(db);
    }
    db.execute_batch(
        "CREATE TEMP VIEW new_opening_settings AS
         SELECT paused, ordering, opening_limit, tactic_limit, 0 AS tactics_paused
         FROM main.new_opening_settings",
    )?;
    let result = operation(db);
    db.execute_batch("DROP VIEW temp.new_opening_settings")?;
    result
}

#[cfg(test)]
fn prepare_test_tactic_lanes(db: &mut Connection, now: i64) -> Result<(Day, Clock)> {
    with_predecessor_queue_preferences(db, |db| {
        let key = day_at(now)?;
        open_day(db, &key, now)?;
        let day = day(db, &key)?.unwrap();
        let clock = clock(db)?;
        prepare_test_due(db, &day, &clock)?;
        let tactics = tactic_draft(db, &day, clock.tactics)?;
        activate_new(db, &day, &tactics)?;
        Ok((day, clock))
    })
}

#[cfg(test)]
pub fn prepare_test_day(db: &mut Connection, now: i64) -> Result<()> {
    let current_game_queue = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('queue_issued') WHERE name='immediate')",
        [], |row| row.get::<_, bool>(0),
    )?;
    let current_opening_queue = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('opening_route_miss'))",
        [], |row| row.get::<_, bool>(0),
    )?;
    // Restore the predecessor layout after preparing it with today's Queue.
    if !current_game_queue {
        Database::add_game_study_queue_fixture(db)?;
    }
    if !current_opening_queue {
        Database::install_opening_retry(db, true)?;
    }
    let result = prepare_required_test_day(db, now).and_then(|_| game_openings::prepare_test(db, now));
    if !current_opening_queue {
        Database::remove_opening_retry_fixture(db)?;
    }
    if !current_game_queue {
        Database::remove_game_study_queue_fixture(db)?;
    }
    result
}

#[cfg(test)]
pub(crate) fn prepare_required_test_day(db: &mut Connection, now: i64) -> Result<()> {
    let (day, clock) = prepare_test_tactic_lanes(db, now)?;
    let input = openings(db, &day, &clock)?;
    let draft = input.draft(clock.openings, &input.ordered(None), "standard");
    activate_new(db, &day, &draft)?;
    order::prepare_test(db, now)
}

#[cfg(test)]
mod tests;
