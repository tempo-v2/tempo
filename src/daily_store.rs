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
           AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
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
           SELECT card_id,due_at,schedule_version,availability_version,tactic_source,game_played_day,game_recency_exempt,
                  scope_{bank},slot_{bank}
           FROM prepared_queue INDEXED BY prepared_due
           WHERE active=1 AND reserved=0 AND kind=?1 AND due_at IS NOT NULL AND due_at<=?2
             AND (due_at,card_id)>(?3,?4)
           ORDER BY due_at,card_id LIMIT ?5
         )
         SELECT card_id,due_at,schedule_version,scope_{bank},slot_{bank},
           (?1='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=page.card_id))
           AND schedule_version<=?9 AND availability_version<=?6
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
          AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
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
    Ok(capture_opening_input(db, day, clock, false, stopped).await?.0)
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
    bytes += saved_order.keys().map(|key| key.len() + size_of::<(String, usize)>()).sum::<usize>();
    input.saved_order = saved_order;
    // Manual rebuild must capture its mandatory priority proof first.
    if !manual_rebuild || !priority {
        input.capture_scores(db, day, &mut bytes, &stopped).await?;
    }
    Ok((input, bytes))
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
            introduced: HashSet::new(),
            pinned: HashSet::new(),
            limit: 0,
            saved_order: HashMap::new(),
            encounters: HashMap::new(),
        }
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
            let mut scores = db.prepare_cached(
                "SELECT c.id,e.score FROM daily_encounter_head h
                 CROSS JOIN daily_clock d ON d.authoring=h.authoring
                 CROSS JOIN json_each(?2) member
                 CROSS JOIN active_cards c ON c.id=member.value
                 CROSS JOIN daily_encounter e ON (e.day,e.position)=(h.day,c.position_id)
                 WHERE h.day=?1 AND e.score>0",
            )?;
            let batch = scores.query_map((&day.key, &page), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            // Charge only after the entire page has returned. An interrupted
            // resumable query must not charge its retry twice.
            let retained = batch.iter().map(|(key, _)| encounter_bytes(key)).sum::<usize>();
            if retained > CAPTURE_BYTES.saturating_sub(*bytes) {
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
            if scoped || manual_rebuild {
                *bytes += 3 * (card.len() + size_of::<(String, i64)>());
                ensure!(*bytes <= CAPTURE_BYTES, Preparing);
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
        bytes += key.len() + size_of::<(String, usize)>();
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
           AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))",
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
mod tests {
    use super::*;
    use crate::{
        catalog, chess, queue_store, review,
        study::{AnswerAction, AnswerIntentV1, Next},
    };
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    #[test]
    fn daily_preparation_does_not_depend_on_selection() {
        // Only skip an explicitly test-only item, up to its unindented
        // closing brace. Production can follow it (opening_pass::member_current).
        fn without_test_item(source: &str, item: &str) -> String {
            let marker = format!("\n#[cfg(test)]\n{item}");
            let (before, body) = source.split_once(&marker).expect("missing test-only item");
            let (_, after) = body.split_once("\n}\n").expect("missing test item terminator");
            format!("{before}\n{after}")
        }
        let rebuild = without_test_item(include_str!("daily_store/rebuild.rs"), "fn fixture_with_slots(");
        for (path, source) in [
            ("daily_store", include_str!("daily_store.rs")),
            ("order", include_str!("daily_store/order.rs")),
            ("add_new", include_str!("daily_store/add_new.rs")),
            ("game_openings", include_str!("daily_store/game_openings.rs")),
            ("opening_pass", include_str!("daily_store/opening_pass.rs")),
            ("priority", include_str!("daily_store/priority.rs")),
            ("rebuild", rebuild.as_str()),
        ] {
            let production = without_test_item(source, "mod tests {");
            assert!(!production.contains("queue_store"), "{path} imports the selector");
        }
        for (path, source) in [
            ("opening_rank", include_str!("opening_rank.rs")),
            ("focus", include_str!("daily_store/focus.rs")),
            ("forecast", include_str!("daily_store/forecast.rs")),
            ("correction_count", include_str!("daily_store/game_openings/correction_count.rs")),
        ] {
            assert!(!source.contains("queue_store"), "{path} imports the selector");
        }
        // Require explicit paths to the named Queue contracts. Grouped root
        // imports and parent aliases would hide the owner from this check.
        fn check_dependencies(path: &str, source: &str, owners: &[&str], imports: &[&str]) {
            let compact = source.split_whitespace().collect::<String>();
            assert!(!compact.contains("super::"), "{path} imports its parent");
            for reference in compact.split("crate::").skip(1) {
                let owner = reference.split("::").next().unwrap();
                assert!(owners.contains(&owner), "{path} depends on unauthorized owner {owner}");
            }
            for line in source.lines() {
                if let Some(import) = line.trim_start().strip_prefix("use ") {
                    let root = import.split("::").next().unwrap();
                    assert!(imports.contains(&root), "{path} imports {root}");
                }
            }
        }
        check_dependencies("queue", include_str!("queue.rs"), &[], &["rand", "serde"]);
        check_dependencies("queue_projection", include_str!("queue_projection.rs"), &[], &["anyhow", "rusqlite"]);
        let priority = without_test_item(include_str!("opening_priority.rs"), "mod tests {");
        check_dependencies("opening_priority", &priority, &["daily_plan", "daily_openings", "queue"],
            &["crate", "anyhow", "rusqlite", "serde", "serde_json", "std"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mature_held_capture_recovers_on_expiry_and_upgrade() -> Result<()> {
        for retained in [false, true] {
            let files = tempfile::tempdir()?;
            let path = files.path().join("mature-held.sqlite3");
            let mut db = if retained {
                drop(Database::predecessor(&path, 111)?);
                Database::open(&path)?
            } else {
                Database::init(&path)?
            };
            let now = Utc::now().timestamp();
            let day = day_at(now)?;
            tactic(&db, "recall", Some(now + 86_400 * 30))?;
            db.execute("UPDATE cards SET tactic_captured=1 WHERE id='recall'", [])?;
            while !queue_store::seed_batch(&mut db)? {}
            crate::capture_recall::restart(&db, "recall", 0)?;
            queue_store::hold_card(&db, "recall", "tactic", Some(&day))?;
            // A predecessor hold may have cancelled a one-shot reservation.
            db.execute("DELETE FROM queue_pending WHERE card_id='recall'", [])?;
            assert!(crate::capture_recall::waiting(&db, "recall")?);
            for other in ["one", "two", "three"] {
                crate::opening_retry::completed(&db, other)?;
            }
            assert!(!crate::capture_recall::waiting(&db, "recall")?);
            let prior = db::learning_snapshot(&db, "recall")?;
            drop(db);
            if retained {
                Database::migrate_games(&path)?;
            }
            let mut db = Database::init(&path)?;
            prepare_test_day(&mut db, now)?;
            assert!(db.query_row(
                "SELECT reserved=0 AND tactic_hold_until=?1 AND due_at>?2
                 FROM prepared_queue WHERE card_id='recall'", (&day,now), |r| r.get::<_,bool>(0))?);
            let dataset = db::dataset(&db)?;
            let writer = Writer::start(db, None)?;
            let guard = WorkerSqlGuard::default();
            assert!(guarded_worker_turn(&path, &writer, now, Lane::Day, &mut None, &guard).await?);
            assert_worker_guard(&guard);
            let read = Database::read(&path)?;
            assert_eq!(db::learning_snapshot(&read, "recall")?, prior);
            assert!(read.query_row(
                "SELECT EXISTS(SELECT 1 FROM capture_recall_candidates WHERE card_id='recall'
                 AND started_at_completion=0)", [], |r| r.get::<_,bool>(0))?,
                "expiry lost a mature outstanding confirmation (retained={retained})");
            let issued = writer.submit_before(false, Instant::now() + Duration::from_secs(2), None, move |db| {
                let review = review::next_requested(db, (
                    Next { after: None, dataset: Some(dataset) }, Some(queue_store::TacticSource::Captured),
                ))?.context("future review must still receive its owed confirmation")?;
                crate::study_store::test_attempt_card(db, review.attempt)
            })?.wait().await?;
            assert_eq!(issued, "recall");
            assert_eq!(db::learning_snapshot(&read, "recall")?, prior);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn day_worker_expires_only_one_due_tactic_hold_batch() -> Result<()> {
        for recreate_unhold in [false, true] {
            exercise_hold_expiry(recreate_unhold).await?;
        }
        Ok(())
    }

    async fn exercise_hold_expiry(recreate_unhold: bool) -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("day-expiry.sqlite3");
        let mut db = Database::init(&path)?;
        if recreate_unhold {
            // SQLite does not promise a relative order for two AFTER UPDATE
            // triggers. Re-register the same trigger after the candidate trigger.
            let sql: String = db.query_row(
                "SELECT sql FROM sqlite_schema WHERE type='trigger' AND name='capture_recall_unhold'",
                [], |row| row.get(0))?;
            db.execute_batch("DROP TRIGGER capture_recall_unhold")?;
            db.execute_batch(&sql)?;
        }
        let now = Utc::now().timestamp();
        let today = day_at(now)?;
        for n in 0..35 {
            tactic(&db, &format!("held-{n:02}"), None)?;
        }
        db.execute("UPDATE cards SET tactic_captured=1 WHERE id LIKE 'held-%'", [])?;
        while !queue_store::seed_batch(&mut db)? {}
        for n in 0..35 {
            let until = match n {
                33 => Some("9999-12-31"),
                34 => None,
                _ => Some(today.as_str()),
            };
            let card = format!("held-{n:02}");
            crate::capture_recall::restart(&db, &card, 0)?;
            queue_store::hold_card(&db, &card, "tactic", until)?;
        }
        // Retained waiting captures may have lost their reservation before
        // confirmation-aware cancellation. Expiry must rebuild every projection.
        db.execute("DELETE FROM queue_pending WHERE card_id LIKE 'held-%'", [])?;
        prepare_test_day(&mut db, now)?;
        let current = |db: &Connection| db.query_row(
            "SELECT basis=revision FROM study_order_state", [], |r| r.get::<_, bool>(0));
        assert!(current(&db)?);
        assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_waiting", [], |r| r.get::<_, i64>(0))?, 35);
        let restored = |db: &Connection| db.query_row(
            "SELECT count(*) FROM prepared_queue p JOIN queue_pending q USING(card_id)
             JOIN capture_recall_candidates c USING(card_id)
             WHERE p.reserved=1 AND p.tactic_hold_until IS NULL AND p.availability_version=q.availability
               AND c.started_at_completion=0", [], |r| r.get::<_, i64>(0));
        assert_eq!(restored(&db)?, 0);
        db.execute_batch(
            "CREATE TRIGGER reject_revision BEFORE UPDATE OF personal_tactics ON daily_clock
             BEGIN SELECT RAISE(ABORT, 'injected revision failure'); END;",
        )?;
        let writer = Writer::start(db, None)?;
        let db = Database::read(&path)?;
        let revision = || db.query_row("SELECT personal_tactics FROM daily_clock WHERE singleton=1",
            [], |r| r.get::<_, i64>(0));
        let initial = revision()?;
        let failure = tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::Day, &mut None))
            .expect_err("the expiry revision must fail");
        assert!(format!("{failure:#}").contains("injected revision failure"), "{failure:#}");
        assert_eq!(revision()?, initial);
        assert!(current(&db)?);
        assert_eq!(db.query_row("SELECT count(*) FROM queue_pending", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM capture_recall_candidates", [], |r| r.get::<_, i64>(0))?, 0);
        assert_eq!(db.query_row(
            "SELECT count(*) FROM prepared_queue WHERE tactic_hold_until=?1",
            [&today], |r| r.get::<_, i64>(0))?, 33, "expiry must roll back with its revision");
        writer.submit_before(false, Instant::now() + Duration::from_secs(2), None, |db| {
            db.execute_batch("DROP TRIGGER reject_revision")?;
            Ok(())
        })?.wait().await?;
        async fn changes(writer: &Writer) -> Result<u64> {
            writer.submit_before(false, Instant::now() + Duration::from_secs(2), None,
                |db| Ok(db.total_changes()))?.wait().await
        }
        let guard = WorkerSqlGuard::default();
        for (worked, released, delta) in [(true, 18, 1), (true, 33, 2), (false, 33, 2)] {
            let before = changes(&writer).await?;
            let changed = guarded_worker_turn(&path, &writer, now, Lane::Day, &mut None, &guard).await?;
            let affected = changes(&writer).await? - before;
            eprintln!("Day hold expiry changed {affected} rows including triggers");
            assert!(affected <= 128, "expiry changed {affected} rows including triggers");
            assert_eq!(affected != 0, worked);
            assert_eq!(changed, worked);
            assert!(!current(&db)?);
            assert_eq!(restored(&db)?, released);
            assert_eq!(revision()?, initial + delta);
            assert_eq!(db.query_row(
                "SELECT count(*) FROM prepared_queue WHERE card_id LIKE 'held-%' AND tactic_hold_until IS NULL",
                [], |r| r.get::<_, i64>(0))?, released);
            assert_eq!(db.query_row(
                "SELECT count(*) FROM prepared_queue WHERE (card_id='held-33' AND tactic_hold_until='9999-12-31')
                 OR (card_id='held-34' AND tactic_hold_until='~')", [], |r| r.get::<_, i64>(0))?, 2);
            assert_eq!(db.query_row("SELECT count(*) FROM study_card_holds", [], |r| r.get::<_, i64>(0))?, 35);
        }
        assert_worker_guard(&guard);
        Ok(())
    }

    fn peek(db: &Connection, now: i64) -> Result<Option<(String, String)>> {
        order::peek_test(db, now)
    }

    fn tactic(db: &Connection, card: &str, due_at: Option<i64>) -> Result<()> {
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
            VALUES(?1,'tactic',?1,'white',?2,?1,'[\"e2e4\"]')",
            (card, chess::fen(&chess::position("")?)),
        )?;
        if let Some(due_at) = due_at {
            db.execute(
                "INSERT INTO learning VALUES(?1,1.0,1.0,?2,?2)",
                (card, due_at),
            )?;
        }
        Ok(())
    }

    use std::sync::{Arc as GuardArc, Mutex};

    #[derive(Default)]
    struct WorkerSqlObservation {
        denied: Vec<String>,
        reader_checks: usize,
        correction_reads: usize,
        writer_checks: usize,
        accessed: Vec<(Lane, bool)>,
        due_focus_pending_read: bool,
    }

    #[derive(Clone, Default)]
    struct WorkerSqlGuard(GuardArc<Mutex<WorkerSqlObservation>>);

    thread_local! {
        static WORKER_READ_GUARD: RefCell<Option<(Lane, WorkerSqlGuard)>> = const { RefCell::new(None) };
    }

    thread_local! {
        static SCHEDULER_SQL_GUARD: RefCell<Option<WorkerSqlGuard>> = const { RefCell::new(None) };
        static SCHEDULER_SQL_LANE: Cell<Option<Lane>> = const { Cell::new(None) };
    }

    pub(super) struct SchedulerLaneGuard(bool);

    impl Drop for SchedulerLaneGuard {
        fn drop(&mut self) {
            if self.0 {
                WORKER_READ_GUARD.with(|current| current.replace(None));
            }
        }
    }

    pub(super) fn guard_scheduler_lane(lane: Lane) -> SchedulerLaneGuard {
        if SCHEDULER_SQL_LANE.with(|only| only.get().is_some_and(|only| only != lane)) {
            return SchedulerLaneGuard(false);
        }
        let guard = SCHEDULER_SQL_GUARD.with(|current| current.borrow().clone());
        if let Some(guard) = guard {
            WORKER_READ_GUARD.with(|current| current.replace(Some((lane, guard))));
            SchedulerLaneGuard(true)
        } else {
            SchedulerLaneGuard(false)
        }
    }

    pub(super) fn guard_scheduler_write<T>(
        mut apply: impl FnMut(&mut Connection) -> Result<T> + Send + 'static,
    ) -> impl FnMut(&mut Connection) -> Result<T> + Send + 'static {
        let guard = SCHEDULER_SQL_GUARD.with(|current| current.borrow().is_some())
            .then(|| WORKER_READ_GUARD.with(|current| current.borrow().clone()))
            .flatten();
        move |db| {
            if let Some((lane, guard)) = &guard {
                install_worker_guard(db, *lane, guard.clone(), true);
                let result = apply(db);
                db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                db.flush_prepared_statement_cache();
                result
            } else {
                apply(db)
            }
        }
    }

    pub(super) fn has_worker_read_guard() -> bool {
        WORKER_READ_GUARD.with(|current| current.borrow().is_some())
    }

    pub(super) fn install_worker_read_guard(db: &Connection) {
        WORKER_READ_GUARD.with(|current| {
            if let Some((lane, guard)) = current.borrow().clone() {
                install_worker_guard(db, lane, guard, false);
            }
        });
    }

    // Day claims a local day and carries Queue reservations. Openings captures
    // current Catalog routes and Queue eligibility, then changes only its lane.
    // Tactics reads available Queue work and publishes only its introduction lane.
    // Due replaces its addressed generation alongside an Order that can use it.
    // Add New reads its inbox and captures the proposed Queue lane. Staging
    // validates published availability and the final write switches only its
    // own lane head and allowance while settling the addressed receipt.
    // Order captures its prepared inputs and publishes order rows. Catalog
    // views and SQLite foreign keys account for the named underlying reads.
    fn allowed_worker_read_columns(
        lane: Lane,
        writer: bool,
        table: &str,
    ) -> &'static [&'static str] {
        if lane == Lane::OpeningCorrectionCount {
            return match (writer, table) {
                (_, "daily_clock") => &["authoring", "singleton"],
                (false, "opening_priority") => &["id", "target", "reply_epoch", "game_generation", "game_prefix", "game_line", "state"],
                (true, "opening_priority") => &["id", "game_line", "state"],
                (false, "opening_correction_route") => &["", "goal", "authoring", "replies", "retry_after"],
                (true, "opening_correction_route") => &["goal"],
                (false, "opening_catalog_line" | "active_opening_position" | "active_opening_routes" |
                    "opening_catalog_head" | "opening_catalog_reply" | "openings" |
                    "active_cards" | "cards" | "catalog_visible_cards" | "candidates") =>
                    allowed_worker_read_columns(Lane::GameOpening, false, table),
                _ => &[],
            };
        }
        match (lane, writer, table) {
            (Lane::Openings | Lane::AddNew, false, "daily_encounter_head") => &["day", "authoring"],
            (Lane::Openings | Lane::AddNew, false, "daily_encounter") => &["day", "position", "score"],
            (Lane::AddNew, true, "study_add_new") => &["day", "expires", "kind", "opening_focus", "outcome", "quantity", "request"],
            (Lane::TacticAddNew, true, "study_add_new") => &["outcome", "request"],
            (Lane::AddNew | Lane::TacticAddNew, false, "study_add_new") => &["ROWID", "day", "expires", "kind", "opening_focus", "outcome", "quantity", "request"],
            (Lane::GameOpening, _, "study_order_state") => &["basis", "cursor", "day", "complete", "size", "grouped_ready", "authored_prefix_ready", "head", "revision", "singleton"],
            (Lane::GameOpening, _, "study_order_entry") => &["generation", "ordinal"],
            (Lane::GameOpening, false, "opening_priority") => &["game_after", "game_generation", "game_line", "game_prefix", "id", "reply_epoch", "state", "target"],
            (Lane::GameOpening, false, "opening_game_goals") => &["game_after", "game_generation", "game_prefix", "id", "reply_epoch", "target"],
            (Lane::GameOpening, false, "current_opening_route_pause") => &["line", "version"],
            (Lane::GameOpening, false, "active_opening_route_identity") => &["id", "epoch"],
            (Lane::GameOpening, false, "opening_catalog_line_epoch") => &["repertoire", "color", "generation", "line", "epoch"],
            (Lane::GameOpening, false, "opening_route_miss") =>
                &["line", "version", "route_epoch", "card", "answer_version", "reply_epoch"],
            (Lane::GameOpening, _, "study_order_game_scan") => &["day", "after_goal", "singleton", "waiting_work"],
            (Lane::GameOpening, _, "queue_issued") => &["card_id", "work"],
            (Lane::GameOpening, false, "queue_state") => &["selected", "singleton"],
            (Lane::GameOpening, false, "daily_day") => &["day", "due_head"],
            (Lane::GameOpening, false, "new_opening_settings") => &["paused"],
            (Lane::GameOpening, false, "opening_study_focus") => &["active", "color", "day", "line", "repertoire", "request"],
            (Lane::GameOpening, false, "study_card_holds") => &["card", "until_day"],
            (Lane::GameOpening, false, "daily_due") => &["card_id", "day", "generation", "schedule_version"],
            (Lane::GameOpening, false, "daily_clock") => &["authoring", "singleton"],
            (Lane::GameOpening, false, "study_order_route_defer") => &["authoring", "availability", "card", "day", "schedule"],
            (Lane::GameOpening, false, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "kind", "schedule_version"],
            (Lane::GameOpening, false, "opening_catalog_line") => &["color", "drill_path", "drill_root", "generation", "line", "repertoire"],
            (Lane::GameOpening, false, "active_opening_position") => &["answers", "color", "id", "position_id", "repertoire_id"],
            (Lane::GameOpening, false, "active_opening_routes") => &["color", "id", "repertoire_id", "route", "start_at"],
            (Lane::GameOpening, false, "candidates") => &["line"],
            (Lane::GameOpening, false, "opening_catalog_head") => &["color", "generation", "repertoire"],
            (Lane::GameOpening, false, "opening_catalog_reply") => &["card", "color", "context", "epoch", "generation", "position", "quarantined", "repertoire", "title"],
            (Lane::GameOpening, false, "openings") => &["canonical_route", "id", "start_at"],
            (Lane::GameOpening, false, "active_cards") => &["answer_version", "answers", "color", "fen", "id", "kind", "position_id", "repertoire_id"],
            (Lane::GameOpening, false, "cards" | "catalog_visible_cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "opening_retired", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::AddNew, false, "daily_clock") => &["authoring", "coverage", "current_day", "introduction_reset", "last_order_day", "openings", "priority", "sequence", "tactics"],
            (Lane::TacticAddNew, false, "daily_clock") => &["authoring", "coverage", "current_day", "last_order_day", "openings", "priority", "sequence", "tactics"],
            (Lane::AddNew, true, "daily_clock") => &["authoring", "coverage", "current_day", "introduction_reset", "last_order_day", "new_generation", "openings", "priority", "sequence", "tactics"],
            (Lane::TacticAddNew, true, "daily_clock") => &["authoring", "coverage", "current_day", "last_order_day", "new_generation", "openings", "priority", "sequence", "tactics"],
            (Lane::AddNew, _, "daily_day") => &["commitments", "cutoff", "day", "due_coverage", "due_head", "fresh_order", "high_water", "intake_state", "mix_balance", "mode", "opening_charged", "opening_extra", "opening_limit", "opening_new_head", "opening_order", "order_profile", "openings_version", "tactic_charged", "tactic_extra", "tactic_first_grades", "tactic_limit", "tactic_new_head", "tactics_version"],
            (Lane::TacticAddNew, _, "daily_day") => &["commitments", "cutoff", "day", "due_coverage", "due_head", "fresh_order", "high_water", "intake_state", "mix_balance", "mode", "opening_charged", "opening_extra", "opening_limit", "opening_new_head", "opening_order", "openings_version", "tactic_charged", "tactic_extra", "tactic_first_grades", "tactic_limit", "tactic_new_head", "tactics_version"],
            (Lane::AddNew, _, "new_opening_settings") => &["paused"],
            (Lane::TacticAddNew, _, "new_opening_settings") => &["paused", "tactics_paused"],
            (Lane::AddNew | Lane::TacticAddNew, false, "daily_new") => &["card_id", "committed", "day", "generation"],
            (Lane::AddNew | Lane::TacticAddNew, false, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "kind", "reserved", "schedule_version", "tactic_source"],
            (Lane::AddNew | Lane::TacticAddNew, _, "study_card_holds") => &["card", "until_day"],
            // Catalog-owned prerequisites and the published Queue availability
            // of their exact card addresses are needed only for opening intake.
            (Lane::AddNew, false, "active_opening_position") => &["answers", "color", "id", "position_id", "repertoire_id"],
            (Lane::AddNew, false, "active_opening_routes") => &["color", "id", "repertoire_id", "route", "start_at"],
            (Lane::AddNew, false, "json_each") => &["value"],
            (Lane::AddNew, _, "metadata") => &["dataset"],
            (Lane::AddNew, false, "opening_catalog_line") => &["color", "generation", "line", "repertoire"],
            // Focus admits one extra slot only for the addressed current request.
            (Lane::AddNew, false, "opening_study_focus") => &["active", "color", "day", "line", "repertoire", "request"],
            (Lane::AddNew, true, "opening_study_focus") => &["active", "day", "request"],
            // Priority uses only the published reply epoch and Queue-owned
            // goal/completion facts for the proposed allowance.
            (Lane::AddNew, false, "current_opening_catalog_reply") => &["card", "epoch"],
            (Lane::AddNew, false, "opening_priority") => &["completion_cards", "game_line", "id", "reply_epoch", "state", "summary", "target"],
            (Lane::AddNew, false, "opening_priority_introduction") => &["authoring", "card_id", "introduction_reset", "schedule_version"],
            (Lane::AddNew, true, "opening_priority") => &["id", "state"],
            (Lane::AddNew, false, "opening_priority_projection") => &["allowance", "commitments", "day", "openings", "paused", "prefix", "prefix_generation", "priority", "processed_through", "revision"],
            (Lane::AddNew, true, "opening_priority_projection") => &["allowance", "commitments", "day", "openings", "paused", "priority", "processed_through", "revision", "singleton"],
            (Lane::AddNew, false, "daily_opening_order") => &["card_id", "day", "ordinal"],
            (Lane::AddNew, false, "daily_new_prefix") => &["generation", "ordinal", "payload"],
            (Lane::AddNew, false, "openings") => &["canonical_route", "id", "start_at"],
            (Lane::AddNew, false, "queue_issued" | "queue_pending") => &["availability", "card_id"],
            // Slot validation uses active_cards and expands its underlying
            // Catalog views. Even tactic staging prepares the same statement.
            (Lane::AddNew, false, "cards") | (Lane::AddNew | Lane::TacticAddNew, true, "cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::AddNew, false, "catalog_visible_cards") | (Lane::AddNew | Lane::TacticAddNew, true, "catalog_visible_cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "opening_retired", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::AddNew | Lane::TacticAddNew, true, "active_cards") => &["id"],
            (Lane::AddNew, false, "opening_catalog_head") | (Lane::AddNew | Lane::TacticAddNew, true, "opening_catalog_head") => &["color", "generation", "repertoire"],
            (Lane::AddNew, false, "opening_catalog_reply") => &["card", "color", "context", "epoch", "generation", "position", "quarantined", "repertoire", "title"],
            (Lane::AddNew | Lane::TacticAddNew, true, "opening_catalog_reply") => &["card", "color", "context", "generation", "quarantined", "repertoire", "title"],
            (Lane::AddNew | Lane::TacticAddNew, true, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "kind", "reserved", "tactic_source"],
            // Publication checks stage completeness and updates the lane
            // counters and order revision through the named Queue triggers.
            (Lane::AddNew | Lane::TacticAddNew, true, "daily_new") => &["committed", "day", "generation", "kind", "waiting"],
            (Lane::AddNew | Lane::TacticAddNew, true, "daily_new_size") => &["day", "generation", "kind", "ready", "total"],
            (Lane::AddNew | Lane::TacticAddNew, true, "daily_new_stage") => &["day", "expires", "generation", "kind"],
            (Lane::AddNew | Lane::TacticAddNew, true, "study_order_state") => &["basis", "captured_revision", "revision", "singleton"],
            (Lane::Day, false, "daily_clock") => &["authoring", "coverage", "current_day", "last_order_day", "openings", "priority", "sequence", "tactics"],
            (Lane::Day, false, "prepared_queue") => &["tactic_hold_until"],
            (Lane::Day, true, "active_cards") => &["id"],
            (Lane::Day, true, "cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Day, true, "catalog_visible_cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "opening_retired", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Day, true, "daily_clock") => &["current_day", "cutover_day", "openings", "personal_tactics", "sequence", "tactics"],
            (Lane::Day, true, "daily_day") => &["day", "opening_charged", "opening_new_head", "tactic_charged", "tactic_new_head"],
            (Lane::Day, true, "daily_due") => &["day"],
            (Lane::Day, true, "daily_due_size") => &["day"],
            (Lane::Day, true, "daily_new") => &["committed", "day", "generation", "kind", "waiting"],
            (Lane::Day, true, "daily_new_size") => &["day", "generation", "kind", "ready", "total"],
            (Lane::Day, true, "daily_new_stage") => &["day"],
            (Lane::Day, true, "daily_opening_order") => &["day"],
            (Lane::Day, true, "forecast_claim") => &["day"],
            (Lane::Day, true, "new_opening_settings") => &["opening_limit", "ordering", "tactic_limit"],
            (Lane::Day, true, "opening_catalog_head") => &["color", "generation", "repertoire"],
            (Lane::Day, true, "opening_catalog_reply") => &["card", "color", "context", "generation", "quarantined", "repertoire", "title"],
            (Lane::Day, true, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "kind", "reserved", "tactic_source"],
            (Lane::Day, true, "study_order_state") => &["basis", "captured_revision", "revision", "singleton"],
            (Lane::Due | Lane::Order, false, "opening_route_miss") =>
                &["line", "version", "route_epoch", "ply", "card", "answer_version", "reply_epoch", "assessment", "after_completion", "required_completions"],
            (Lane::Due | Lane::Order, false, "current_opening_route_pause") => &["line", "version"],
            (Lane::Due | Lane::Order, false, "active_opening_route_identity") => &["id", "epoch"],
            (Lane::Due | Lane::Order, false, "opening_catalog_line_epoch") =>
                &["repertoire", "color", "generation", "line", "epoch"],
            (Lane::Due | Lane::Order, _, "study_order_retry_state") => &["singleton", "epoch"],
            (Lane::Due | Lane::Order, _, "study_order_retry_defer") =>
                &["day", "card", "availability", "schedule", "authoring", "epoch"],
            (Lane::Due | Lane::Order, false, "study_recent_completion") => &["card", "completed"],
            (Lane::Due, false, "active_cards") => &["answer_version", "answers", "fen", "color", "id", "kind", "position_id", "repertoire_id"],
            (Lane::Due, false, "active_opening_position") => &["answers", "color", "id", "position_id", "repertoire_id"],
            (Lane::Due, false, "active_opening_routes") => &["color", "id", "repertoire_id", "route", "start_at"],
            (Lane::Due, false, "cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Due, false, "catalog_visible_cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "opening_retired", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Due, false, "review_schedule_rebase") => &["day", "sequence"],
            (Lane::Due, false, "daily_clock") => &["authoring", "coverage", "current_day", "due_generation", "last_order_day", "openings", "priority", "sequence", "tactics"],
            (Lane::Due, false, "daily_day") => &["commitments", "cutoff", "day", "due_coverage", "due_head", "fresh_order", "high_water", "intake_state", "mix_balance", "mode", "opening_extra", "opening_limit", "opening_new_head", "opening_order", "openings_version", "tactic_extra", "tactic_first_grades", "tactic_limit", "tactic_new_head", "tactics_version"],
            (Lane::Due, false, "daily_due") => &["card_id", "day", "generation", "kind", "ordinal", "schedule_version"],
            (Lane::Due, false, "daily_due_size") => &["day", "generation", "remaining"],
            (Lane::Due, false, "daily_new") => &["availability_version", "card_id", "committed", "day", "generation", "kind", "ordinal", "waiting"],
            (Lane::Due, false, "daily_new_size") => &["day", "generation", "kind", "ready", "total"],
            (Lane::Due, false, "daily_new_unlock") => &["generation", "parent"],
            (Lane::Due, false, "forecast_order_state") => &["bank", "singleton"],
            // Due's replacement Order can match bounded Catalog answers and
            // join the resulting teachable IDs to exact Focus pending work.
            // Its whole exact route is capped at MAX_PLIES and 32 KiB, and
            // Catalog reply payloads at 16 KiB each under CAPTURE_BYTES.
            (Lane::Day, true, "queue_issued") => &["card_id", "work"],
            (Lane::Day, true, "queue_pending") => &["card_id"],
            (Lane::Day, true, "opening_game_lease") => &["introduction", "work"],
            (Lane::Due, false, "json_each") => &["value"],
            (Lane::Due, false, "learning") => &["card_id"],
            (Lane::Due, false, "new_opening_settings") => &["paused", "tactics_paused"],
            (Lane::Due, false, "opening_catalog_head") => &["color", "generation", "repertoire"],
            (Lane::Due, false, "opening_catalog_line") => &["color", "generation", "line", "repertoire"],
            (Lane::Due, false, "opening_reply_line") => &["card", "line"],
            (Lane::Due, false, "study_order_route_defer") => &["authoring", "availability", "card", "day", "schedule"],
            (Lane::Due, false, "opening_catalog_reply") => &["card", "color", "context", "epoch", "generation", "position", "quarantined", "repertoire", "title"],
            (Lane::Due, false, "opening_study_focus") => &["active", "color", "day", "line", "repertoire", "request"],
            (Lane::Due, false, "openings") => &["canonical_route", "id", "start_at"],
            (Lane::Due, false, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "game_played_day", "game_recency_exempt", "kind", "reserved", "schedule_version", "scope_a", "slot_a", "tactic_hold_until", "tactic_source"],
            (Lane::Due, false, "prepared_queue_state") => &["ready", "singleton"],
            (Lane::Due, false, "queue_issued") => &["card_id", "work"],
            (Lane::Due, false, "queue_pending") => &["accepted_at", "availability", "available_after", "card_id", "immediate", "kind", "obligation", "opening_focus"],
            (Lane::Due, false, "queue_state") => &["last_kind", "selected", "singleton"],
            (Lane::Due, false, "study_card_holds") => &["card", "until_day"],
            (Lane::Due, false, "study_order_state") => &["authored_prefix_ready", "basis", "cursor", "day", "grouped_ready", "head", "revision", "singleton", "size"],
            // Due stages addressed Queue rows and checks current Catalog existence and holds.
            (Lane::Due, true, "active_cards") => &["id"],
            (Lane::Due, true, "cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Due, true, "prepared_queue") => &["active", "availability_version", "card_id", "game_played_day", "game_recency_exempt", "kind", "reserved", "schedule_version", "tactic_source"],
            (Lane::Due, true, "queue_issued") => &["card_id", "work"],
            (Lane::Due, true, "study_card_holds") => &["card", "until_day"],
            (Lane::Due, true, "daily_clock") => &["authoring", "coverage", "current_day", "due_generation", "last_order_day", "openings", "priority", "sequence", "singleton", "tactics"],
            (Lane::Due, true, "daily_day") => &["day", "due_head"],
            (Lane::Due, true, "daily_due") => &["ROWID", "day", "generation"],
            (Lane::Due, true, "daily_due_size") => &["day", "generation", "remaining"],
            (Lane::Due, true, "queue_state") => &["selected", "singleton"],
            (Lane::Due, true, "study_order_entry") => &["generation"],
            (Lane::Due, true, "study_order_state") => &["authored_prefix_ready", "basis", "captured_revision", "complete", "cursor", "day", "forecast_stage", "generation", "grouped_ready", "head", "opening_unavailable", "rebuild_stage", "required_stage", "revision", "singleton", "size"],
            (Lane::Due, true, "study_order_witness_progress") => &["generation", "singleton"],
            (Lane::Openings | Lane::AddNew, false, "active_cards") => &["id", "position_id"],
            (Lane::Openings, false, "active_opening_position") => &["answers", "color", "id", "position_id", "repertoire_id"],
            (Lane::Openings, false, "active_opening_routes") => &["color", "id", "repertoire_id", "route", "start_at"],
            (Lane::Openings, false, "cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Openings, false, "catalog_visible_cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "opening_retired", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Openings, false, "daily_clock") => &["authoring", "coverage", "current_day", "last_order_day", "openings", "priority", "sequence", "tactics"],
            (Lane::Openings, false, "daily_day") => &["commitments", "cutoff", "day", "due_coverage", "due_head", "fresh_order", "high_water", "intake_state", "mix_balance", "mode", "opening_charged", "opening_extra", "opening_limit", "opening_new_head", "opening_order", "openings_version", "tactic_charged", "tactic_extra", "tactic_first_grades", "tactic_limit", "tactic_new_head", "tactics_version"],
            (Lane::Openings, false, "daily_new") => &["card_id", "committed", "day", "generation", "kind"],
            // The opening worker drains an addressed deferred parent for its current generation.
            (Lane::Openings, false, "daily_new_unlock") => &["generation", "parent"],
            (Lane::Openings, false, "json_each") => &["value"],
            (Lane::Openings, false, "metadata") => &["dataset"],
            (Lane::Openings, false, "new_opening_settings") => &["paused"],
            (Lane::Openings, false, "opening_catalog_head") => &["color", "generation", "repertoire"],
            (Lane::Openings, false, "opening_catalog_line") => &["color", "generation", "line", "repertoire"],
            (Lane::Openings, false, "opening_reply_line") => &["card", "line"],
            (Lane::Openings, false, "study_order_route_defer") => &["authoring", "availability", "card", "day", "schedule"],
            (Lane::Openings, false, "opening_catalog_reply") => &["card", "color", "context", "generation", "position", "quarantined", "repertoire", "title"],
            (Lane::Openings, false, "opening_study_focus") => &["active", "color", "day", "line", "repertoire"],
            (Lane::Openings, false, "openings") => &["canonical_route", "id", "start_at"],
            (Lane::Openings, false, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "kind", "reserved", "schedule_version"],
            (Lane::Openings, false, "queue_issued") => &["availability", "card_id"],
            (Lane::Openings, false, "queue_pending") => &["availability", "card_id"],
            (Lane::Openings, false, "study_card_holds") => &["card", "until_day"],
            (Lane::Openings, true, "active_cards") => &["id"],
            (Lane::Openings, true, "cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Openings, true, "catalog_visible_cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "opening_retired", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Openings, true, "daily_clock") => &["authoring", "coverage", "current_day", "last_order_day", "new_generation", "openings", "priority", "sequence", "tactics"],
            (Lane::Openings, true, "daily_day") => &["commitments", "cutoff", "day", "due_coverage", "due_head", "fresh_order", "high_water", "intake_state", "mix_balance", "mode", "opening_charged", "opening_extra", "opening_limit", "opening_new_head", "opening_order", "openings_version", "tactic_charged", "tactic_extra", "tactic_first_grades", "tactic_limit", "tactic_new_head", "tactics_version"],
            // Bounded generation-zero reclaim deletes by rowid in its selected lane.
            (Lane::Openings, true, "daily_new") => &["ROWID", "committed", "day", "generation", "kind", "waiting"],
            (Lane::Openings, true, "daily_new_size") => &["day", "generation", "kind", "ready", "total"],
            // The final opening publication fences the retained dataset and Focus scope.
            (Lane::Openings, true, "metadata") => &["dataset"],
            (Lane::Openings, true, "opening_study_focus") => &["active", "color", "day", "line", "repertoire"],
            (Lane::Openings, true, "new_opening_settings") => &["paused"],
            (Lane::Openings, true, "opening_catalog_head") => &["color", "generation", "repertoire"],
            (Lane::Openings, true, "opening_catalog_reply") => &["card", "color", "context", "generation", "quarantined", "repertoire", "title"],
            (Lane::Openings, true, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "kind", "reserved", "tactic_source"],
            (Lane::Openings, true, "study_card_holds") => &["card", "until_day"],
            (Lane::Openings, true, "study_order_state") => &["basis", "captured_revision", "revision", "singleton"],
            (Lane::Order, false, "active_cards") => &["answer_version", "answers", "fen", "color", "id", "kind", "position_id", "repertoire_id"],
            (Lane::Order, false, "active_opening_position") => &["answers", "color", "id", "position_id", "repertoire_id"],
            (Lane::Order, false, "active_opening_routes") => &["color", "id", "repertoire_id", "route", "start_at"],
            (Lane::Order, false, "cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Order, false, "catalog_visible_cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "opening_retired", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Order, false, "daily_clock") => &["authoring", "coverage", "current_day", "last_order_day", "openings", "priority", "sequence", "tactics"],
            (Lane::Order, false, "daily_day") => &["commitments", "cutoff", "day", "due_coverage", "due_head", "fresh_order", "high_water", "intake_state", "mix_balance", "mode", "opening_extra", "opening_limit", "opening_new_head", "opening_order", "openings_version", "tactic_extra", "tactic_first_grades", "tactic_limit", "tactic_new_head", "tactics_version"],
            (Lane::Order, false, "daily_due") => &["card_id", "day", "generation", "kind", "ordinal", "schedule_version"],
            (Lane::Order, false, "daily_due_size") => &["day", "generation", "remaining"],
            (Lane::Order, false, "daily_new") => &["availability_version", "card_id", "committed", "day", "generation", "kind", "ordinal", "parents", "waiting"],
            // Order assesses ready/total counters for the current candidate lane.
            (Lane::Order, false, "daily_new_size") => &["day", "generation", "kind", "ready", "total"],
            (Lane::Order, false, "daily_new_unlock") => &["generation", "parent"],
            (Lane::Order, false, "json_each") => &["value"],
            (Lane::Order, false, "learning") => &["card_id"],
            (Lane::Order, false, "new_opening_settings") => &["paused", "tactics_paused"],
            (Lane::Order, false, "opening_catalog_head") => &["color", "generation", "repertoire"],
            (Lane::Order, false, "opening_catalog_line") => &["color", "generation", "line", "repertoire"],
            (Lane::Order, false, "opening_reply_line") => &["card", "line"],
            (Lane::Order, false, "study_order_route_defer") => &["authoring", "availability", "card", "day", "schedule"],
            (Lane::Order, false, "opening_catalog_reply") => &["card", "color", "context", "epoch", "generation", "position", "quarantined", "repertoire", "title"],
            (Lane::Order, false, "opening_study_focus") => &["active", "color", "day", "line", "repertoire", "request"],
            (Lane::Order, false, "openings") => &["canonical_route", "id", "start_at"],
            (Lane::Order, false, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "game_played_day", "kind", "reserved", "schedule_version", "tactic_hold_until", "tactic_source"],
            (Lane::Order, false, "prepared_queue_state") => &["ready", "singleton"],
            (Lane::Order, false, "queue_issued") => &["card_id", "work"],
            (Lane::Order, false, "queue_pending") => &["accepted_at", "availability", "available_after", "card_id", "immediate", "kind", "obligation", "opening_focus"],
            (Lane::Order, false, "queue_state") => &["last_kind", "selected", "singleton"],
            (Lane::Order, false, "study_card_holds") => &["card", "until_day"],
            (Lane::Order, false, "study_order_state") => &["authored_prefix_ready", "basis", "complete", "cursor", "day", "grouped_ready", "head", "opening_unavailable", "revision", "singleton", "size"],
            // Compatible refills reuse up to three exact published suffix rows.
            (Lane::Due | Lane::Order, false, "queue_opening_pass") => &["cursor", "day", "opening_prepared", "plan", "singleton"],
            (Lane::Due | Lane::Order, false, "study_order_entry") => &["affects_kind_order", "availability", "balance", "card", "generation", "kind", "obligation", "opening_pass", "opening_prepared", "ordinal", "pending_accepted_at", "pending_after", "schedule"],
            (Lane::Order, false, "study_order_witness_progress") => &["generation", "singleton"],
            (Lane::Order, true, "daily_clock") => &["authoring", "current_day", "singleton"],
            (Lane::Order, true, "queue_issued") => &["work"],
            (Lane::Order, true, "queue_state") => &["selected", "singleton"],
            (Lane::Order, true, "study_order_entry") => &["generation", "ordinal"],
            (Lane::Order, true, "study_order_state") => &["authored_prefix_ready", "basis", "captured_revision", "complete", "cursor", "day", "forecast_stage", "generation", "grouped_ready", "head", "opening_unavailable", "rebuild_stage", "required_stage", "revision", "singleton", "size"],
            (Lane::Order, true, "study_order_witness_progress") => &["generation", "singleton"],
            (Lane::Tactics, false, "daily_clock") => &["authoring", "coverage", "current_day", "last_order_day", "openings", "priority", "sequence", "tactics"],
            (Lane::Tactics, false, "daily_day") => &["commitments", "cutoff", "day", "due_coverage", "due_head", "fresh_order", "high_water", "intake_state", "mix_balance", "mode", "opening_charged", "opening_extra", "opening_limit", "opening_new_head", "opening_order", "openings_version", "tactic_charged", "tactic_extra", "tactic_first_grades", "tactic_limit", "tactic_new_head", "tactics_version"],
            (Lane::Tactics, false, "daily_new") => &["card_id", "committed", "day", "generation"],
            (Lane::Tactics, false, "new_opening_settings") => &["paused", "tactics_paused"],
            (Lane::Tactics, false, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "kind", "reserved", "schedule_version", "tactic_source"],
            (Lane::Tactics, false, "study_card_holds") => &["card", "until_day"],
            (Lane::Tactics, true, "active_cards") => &["id"],
            (Lane::Tactics, true, "cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Due, true, "catalog_visible_cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "opening_retired", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Tactics, true, "catalog_visible_cards") => &["answer_version", "answers", "capture_order", "color", "context", "fen", "id", "kind", "opening_retired", "played_move", "position_id", "quarantined", "repertoire_id", "retired", "source_game_id", "source_ply", "title", "title_after_answer"],
            (Lane::Tactics, true, "daily_clock") => &["authoring", "coverage", "current_day", "last_order_day", "new_generation", "openings", "priority", "sequence", "tactics"],
            (Lane::Tactics, true, "daily_day") => &["commitments", "cutoff", "day", "due_coverage", "due_head", "fresh_order", "high_water", "intake_state", "mix_balance", "mode", "opening_charged", "opening_extra", "opening_limit", "opening_new_head", "opening_order", "openings_version", "tactic_charged", "tactic_extra", "tactic_first_grades", "tactic_limit", "tactic_new_head", "tactics_version"],
            (Lane::Tactics, true, "daily_new") => &["committed", "day", "generation", "kind", "waiting"],
            (Lane::Openings | Lane::Tactics, true, "daily_new_stage") => &["day", "expires", "generation", "kind"],
            (Lane::Tactics, true, "daily_new_size") => &["day", "generation", "kind", "ready", "total"],
            (Lane::Tactics, true, "new_opening_settings") => &["paused", "tactics_paused"],
            (Lane::Due, true, "opening_catalog_head") => &["color", "generation", "repertoire"],
            (Lane::Tactics, true, "opening_catalog_head") => &["color", "generation", "repertoire"],
            (Lane::Due, true, "opening_catalog_reply") => &["card", "color", "context", "generation", "quarantined", "repertoire", "title"],
            (Lane::Tactics, true, "opening_catalog_reply") => &["card", "color", "context", "generation", "quarantined", "repertoire", "title"],
            (Lane::Tactics, true, "prepared_queue") => &["active", "availability_version", "card_id", "due_at", "kind", "reserved", "tactic_source"],
            (Lane::Tactics, true, "study_card_holds") => &["card", "until_day"],
            (Lane::Tactics, true, "study_order_state") => &["basis", "captured_revision", "revision", "singleton"],
            _ => &[],
        }
    }

    fn allowed_worker_update_columns(
        lane: Lane,
        writer: bool,
        table: &str,
    ) -> &'static [&'static str] {
        match (lane, writer, table) {
            (Lane::AddNew | Lane::TacticAddNew, true, "study_add_new") => &["added", "outcome"],
            (Lane::AddNew | Lane::TacticAddNew, true, "daily_clock") => &["new_generation"],
            // The shared trigger updates charge counters and the shared
            // allowance statement uses CASE to leave the other lane intact.
            (Lane::AddNew, true, "daily_day") => &["opening_charged", "opening_extra", "opening_new_head", "opening_order", "openings_version", "tactic_charged", "tactic_extra"],
            (Lane::TacticAddNew, true, "daily_day") => &["opening_charged", "opening_extra", "tactic_charged", "tactic_extra", "tactic_new_head", "tactics_version"],
            (Lane::AddNew | Lane::TacticAddNew, true, "daily_new_size") => &["ready", "total"],
            (Lane::AddNew | Lane::TacticAddNew, true, "daily_new_stage") => &["expires"],
            (Lane::AddNew | Lane::TacticAddNew, true, "study_order_state") => &["revision"],
            (Lane::AddNew, true, "opening_priority") => &["completion_cards", "state", "summary"],
            (Lane::AddNew, true, "opening_priority_projection") => &["allowance", "commitments", "day", "openings", "paused", "prefix", "prefix_generation", "priority", "processed_through", "revision"],
            (Lane::Day, true, "daily_clock") => &["current_day"],
            (Lane::Day, true, "daily_day") => &["opening_charged", "tactic_charged"],
            (Lane::Day, true, "daily_new_size") => &["ready", "total"],
            (Lane::Day, true, "study_order_state") => &["revision"],
            (Lane::Due, true, "daily_clock") => &["due_generation"],
            (Lane::Due, true, "daily_day") => &["due_coverage", "due_head"],
            (Lane::Due, true, "daily_due_size") => &["remaining"],
            (Lane::Due, true, "study_order_state") => &["authored_prefix_ready", "basis", "captured_revision", "complete", "cursor", "day", "forecast_stage", "generation", "grouped_ready", "head", "opening_unavailable", "required_stage", "revision", "size"],
            (Lane::Openings, true, "daily_day") => &["opening_charged", "opening_new_head", "opening_order", "openings_version", "tactic_charged"],
            (Lane::Openings, true, "daily_new_size") => &["ready", "total"],
            (Lane::Openings, true, "study_order_state") => &["revision"],
            (Lane::Order, true, "study_order_state") => &["authored_prefix_ready", "basis", "captured_revision", "complete", "cursor", "day", "forecast_stage", "generation", "grouped_ready", "head", "opening_unavailable", "required_stage", "revision", "size"],
            (Lane::Openings | Lane::Tactics, true, "daily_clock") => &["new_generation"],
            (Lane::Openings | Lane::Tactics, true, "daily_new_stage") => &["expires"],
            (Lane::Tactics, true, "daily_day") => &["opening_charged", "tactic_charged", "tactic_new_head", "tactics_version"],
            (Lane::Tactics, true, "daily_new_size") => &["ready", "total"],
            (Lane::Tactics, true, "study_order_state") => &["revision"],
            (Lane::Due | Lane::Order, true, "study_order_witness_progress") => &["generation"],
            (Lane::Due | Lane::Order, true, "study_order_retry_defer") =>
                &["availability", "schedule", "authoring", "epoch"],
            _ => &[],
        }
    }

    fn worker_sql_allowed(lane: Lane, writer: bool, event: AuthContext<'_>) -> bool {
        if !matches!(event.database_name, None | Some("main")) {
            return false;
        }
        // Day expiry owns addressed hold release and its exact Store
        // projection/reservation triggers. No other lane gains these writes.
        if lane == Lane::Day && writer {
            if let Some(allowed) = crate::capture_recall::candidate_projection_access(event) {
                return allowed;
            }
            if matches!(event.action,
                AuthAction::Read { table_name: "prepared_queue", column_name: "tactic_hold_until" }
                | AuthAction::Update { table_name: "prepared_queue", column_name: "tactic_hold_until" }
                | AuthAction::Update { table_name: "daily_clock", column_name: "personal_tactics" }) {
                return true;
            }
            if event.accessor == Some("queue_pending_reserve") {
                return matches!(event.action,
                    AuthAction::Read { table_name: "queue_pending" | "prepared_queue", column_name: "card_id" }
                    | AuthAction::Update { table_name: "prepared_queue", column_name: "reserved" });
            }
        }
        if lane == Lane::Rebuild {
            // The manual rebuild combines the existing authored opening input
            // with the prepared-order operations and never changes allowance.
            return match event.action {
                AuthAction::Read { table_name: "queue_rebuild", column_name } =>
                    matches!(column_name, "request" | "day" | "expires" | "state"),
                AuthAction::Update { table_name: "queue_rebuild", column_name: "state" }
                | AuthAction::Update { table_name: "study_order_state", column_name: "rebuild_stage" } => writer,
                AuthAction::Read { table_name: "daily_opening_order", column_name } if !writer =>
                    matches!(column_name, "day" | "card_id" | "ordinal"),
                AuthAction::Read { table_name: "opening_priority_projection", column_name } =>
                    matches!(column_name, "allowance" | "commitments" | "day" | "openings" | "paused" | "prefix" | "prefix_generation" | "priority" | "revision"),
                AuthAction::Read { table_name: "daily_new_prefix", column_name } if !writer =>
                    matches!(column_name, "generation" | "ordinal" | "payload"),
                AuthAction::Read { table_name: "daily_day", column_name: "order_profile" } if !writer => true,
                AuthAction::Read { table_name: "daily_new_stage", column_name } if writer =>
                    matches!(column_name, "day" | "kind" | "generation" | "expires"),
                // Basis::current fences the published priority proof after a reset.
                AuthAction::Read { table_name: "daily_clock", column_name: "introduction_reset" } => true,
                AuthAction::Read { table_name: "daily_clock", column_name: "new_generation" } if writer => true,
                AuthAction::Read { table_name: "daily_new_size", column_name } =>
                    matches!(column_name, "day" | "kind" | "generation" | "ready" | "total"),
                AuthAction::Update { table_name: "daily_day", column_name: "opening_charged" | "tactic_charged" } =>
                    writer && event.accessor == Some("daily_new_insert"),
                AuthAction::Update { table_name: "daily_clock", column_name: "new_generation" }
                | AuthAction::Update { table_name: "daily_new_stage", column_name: "expires" } => writer,
                AuthAction::Insert { table_name: "daily_new_stage" | "daily_new_parent" } => writer,
                _ if writer => {
                    worker_sql_allowed(Lane::Order, true, event)
                        || worker_sql_allowed(Lane::Openings, true, event)
                        || matches!(event.action, AuthAction::Read { .. })
                           && worker_sql_allowed(Lane::Order, false, event)
                }
                _ => worker_sql_allowed(Lane::Order, false, event)
                    || worker_sql_allowed(Lane::Openings, false, event),
            };
        }
        match event.action {
            AuthAction::Read {
                table_name,
                column_name,
            } => {
                // Queue consumes the Learning-owned readiness projection, not
                // the capture confirmation table or its spacing policy.
                if matches!(lane, Lane::Due | Lane::Order) && !writer {
                    match table_name {
                        "capture_recall_waiting" => return column_name == "card_id",
                        "capture_recall" => return event.accessor == Some("capture_recall_waiting")
                            && matches!(column_name, "card_id" | "after_completion"),
                        _ => {}
                    }
                }
                if lane == Lane::GameOpening && !writer {
                    // The published pause is sufficient for Game offer preparation.
                    // Its exact backing reads are permitted only during view expansion.
                    let accessor = match table_name {
                        "opening_route_miss" | "active_opening_route_identity" =>
                            Some("current_opening_route_pause"),
                        "opening_catalog_line_epoch" => Some("active_opening_route_identity"),
                        _ => None,
                    };
                    if let Some(accessor) = accessor {
                        return event.accessor == Some(accessor)
                            && allowed_worker_read_columns(lane, writer, table_name).contains(&column_name);
                    }
                }
                if matches!(lane, Lane::Due | Lane::Order | Lane::GameOpening) && !writer
                    && table_name == "openings" && event.accessor == Some("active_opening_route_identity")
                {
                    return matches!(column_name, "id" | "repertoire_id" | "color");
                }
                if lane == Lane::OpeningCorrectionCount && !writer {
                    // SQLite prepares every column in Catalog's visibility
                    // views. Only allow that expansion through the exact
                    // view chain, and permit only route facts at the surface.
                    let visible = event.accessor == Some("catalog_visible_cards");
                    match table_name {
                        "catalog_visible_cards" => return event.accessor == Some("active_cards")
                            && allowed_worker_read_columns(lane, writer, table_name).contains(&column_name),
                        "opening_catalog_reply" if matches!(column_name, "title" | "context") => return visible,
                        "cards" if matches!(column_name, "title" | "title_after_answer" | "context" |
                            "played_move" | "source_game_id" | "source_ply" | "capture_order") => return visible,
                        _ => {}
                    }
                }
                if matches!((lane, writer, table_name, column_name),
                    (Lane::AddNew, false, "opening_catalog_head", "study_label")
                ) {
                    // SQLite expands the reply epoch view's unused label.
                    // The priority query itself is authorized only for card and epoch.
                    return event.accessor == Some("current_opening_catalog_reply");
                }
                // SQLite expands Catalog's eligibility view even when the
                // worker selects only its card ID. An unrelated trigger or
                // view must not inherit the metadata read.
                let add_new = matches!(lane, Lane::AddNew | Lane::TacticAddNew);
                let catalog_expansion = if add_new {
                    let allowed = match (table_name, column_name) {
                        ("catalog_visible_cards", column) if column != "id" => {
                            event.accessor == Some("active_cards")
                        }
                        ("opening_catalog_reply", "title" | "context") => {
                            event.accessor == Some("catalog_visible_cards")
                        }
                        _ => true,
                    };
                    if !allowed {
                        return false;
                    }
                    event.accessor == Some("catalog_visible_cards")
                } else {
                    event.accessor.is_some()
                };
                let restricted_card_read = table_name == "cards" && !catalog_expansion;
                // Catalog's opening_reply_page reads bounded authored answers.
                // The issued-position witness reads only the selected card's
                // bounded FEN. Due uses this same Order proof when it publishes
                // its replacement together with the order.
                let published_content = matches!(
                    (lane, writer, column_name),
                    (Lane::Openings | Lane::AddNew | Lane::Order | Lane::Due | Lane::GameOpening | Lane::OpeningCorrectionCount, false, "answers")
                        | (Lane::Order | Lane::Due | Lane::GameOpening | Lane::OpeningCorrectionCount, false, "fen")
                );
                (!restricted_card_read
                    || published_content
                    || matches!(
                        column_name,
                        "id" | "kind"
                            | "color"
                            | "repertoire_id"
                            | "position_id"
                            | "quarantined"
                            | "retired"
                            | "answer_version"
                    ))
                    && allowed_worker_read_columns(lane, writer, table_name).contains(&column_name)
            }
            AuthAction::Update {
                table_name,
                column_name,
            } => {
                let allowed = allowed_worker_update_columns(lane, writer, table_name).contains(&column_name);
                if !matches!(lane, Lane::AddNew | Lane::TacticAddNew) {
                    return allowed;
                }
                allowed && match (table_name, column_name) {
                    ("daily_day", "opening_charged" | "tactic_charged") => event.accessor == Some("daily_new_insert"),
                    ("study_order_state", "revision") => matches!(event.accessor, Some("study_order_lanes" | "study_order_insertion" | "study_order_removal")),
                    _ => true,
                }
            }
            AuthAction::Insert { table_name: name } => match (lane, writer) {
                (Lane::Day, true) => matches!(name, "daily_day" | "daily_new" | "daily_new_size"),
                (Lane::AddNew, true) => matches!(name, "daily_new" | "daily_new_parent" | "daily_new_prefix" | "daily_new_size" | "daily_new_stage" | "opening_priority_projection"),
                (Lane::TacticAddNew, true) => matches!(name, "daily_new" | "daily_new_size" | "daily_new_stage"),
                (Lane::Due, true) => matches!(name, "daily_due" | "daily_due_size" | "study_order_entry" | "study_order_route_defer" | "study_order_retry_defer" | "study_order_witness_progress"),
                (Lane::Openings, true) => matches!(name, "daily_new" | "daily_new_size" | "daily_new_stage" | "daily_new_parent"),
                (Lane::Order, true) => matches!(name, "study_order_entry" | "study_order_route_defer" | "study_order_retry_defer" | "study_order_witness_progress"),
                (Lane::Tactics, true) => matches!(name, "daily_new" | "daily_new_size" | "daily_new_stage"),
                (Lane::GameOpening, true) => matches!(name, "study_order_entry" | "study_order_game_scan"),
                (Lane::OpeningCorrectionCount, true) => name == "opening_correction_route",
                _ => false,
            },
            AuthAction::Delete { table_name: name } => match (lane, writer) {
                (Lane::Due, true) => matches!(name, "daily_due" | "daily_due_size" | "study_order_witness_progress"),
                (Lane::Openings | Lane::AddNew | Lane::TacticAddNew, true) => matches!(name, "daily_new"),
                (Lane::Order, true) => matches!(name, "study_order_entry" | "study_order_witness_progress"),
                (Lane::Tactics, true) => matches!(name, "daily_new"),
                (Lane::GameOpening, true) => name == "study_order_game_scan",
                (Lane::OpeningCorrectionCount, true) => name == "opening_correction_route",
                _ => false,
            },
            AuthAction::Function { function_name: "count" }
                if matches!(lane, Lane::Due | Lane::Order) && !writer
                    && event.accessor == Some("capture_recall_waiting") => true,
            AuthAction::Function {
                function_name: name,
            } => match (lane, writer) {
                (Lane::Day, true) => matches!(name, "coalesce" | "row_number"),
                (Lane::Due, false) => matches!(name, "coalesce" | "octet_length"),
                (Lane::Due, true) => matches!(name, "coalesce" | "count"),
                (Lane::Openings | Lane::AddNew, false) => matches!(name, "coalesce" | "octet_length"),
                (Lane::Openings, true) => matches!(name, "coalesce"),
                (Lane::Order, false) => matches!(name, "coalesce" | "octet_length"),
                (Lane::OpeningCorrectionCount, true) => matches!(name, "json_valid" | "octet_length"),
                (Lane::GameOpening | Lane::OpeningCorrectionCount, false) => matches!(name, "coalesce" | "count" | "max" | "octet_length"),
                (Lane::Order, true) => matches!(name, "count"),
                (Lane::Tactics | Lane::AddNew | Lane::TacticAddNew, true) => matches!(name, "coalesce"),
                _ => false,
            },
            AuthAction::Pragma { pragma_name: "busy_timeout", .. } =>
                matches!((lane, writer), (Lane::GameOpening | Lane::OpeningCorrectionCount, true)),
            AuthAction::Select | AuthAction::Transaction { .. } => true,
            _ => false,
        }
    }

    fn install_worker_guard(db: &Connection, lane: Lane, guard: WorkerSqlGuard, writer: bool) {
        db.flush_prepared_statement_cache();
        db.authorizer(Some(move |event: AuthContext<'_>| {
            let mut observed = guard.0.lock().unwrap();
            if writer {
                observed.writer_checks += 1;
            } else {
                observed.reader_checks += 1;
                if lane == Lane::OpeningCorrectionCount {
                    observed.correction_reads += 1;
                }
            }
            if !observed.accessed.contains(&(lane, writer)) {
                observed.accessed.push((lane, writer));
            }
            if worker_sql_allowed(lane, writer, event) {
                if matches!((lane, writer, event.action), (Lane::Due, false, AuthAction::Read {
                    table_name: "queue_pending", column_name: "opening_focus",
                })) {
                    observed.due_focus_pending_read = true;
                }
                Authorization::Allow
            } else {
                observed
                    .denied
                    .push(format!("{lane:?} writer={writer}: {event:?}"));
                Authorization::Deny
            }
        }));
    }

    fn assert_worker_guard(guard: &WorkerSqlGuard) {
        let observed = guard.0.lock().unwrap();
        assert!(observed.reader_checks > 0 && observed.writer_checks > 0);
        assert!(
            observed.denied.is_empty(),
            "Unexpected worker SQL: {:?}",
            observed.denied
        );
    }

    async fn guarded_worker_turn(
        path: &Path,
        writer: &Writer,
        now: i64,
        lane: Lane,
        pass: &mut Option<priority::Work>,
        guard: &WorkerSqlGuard,
    ) -> Result<bool> {
        let deadline = || Instant::now() + Duration::from_secs(2);
        let observing = guard.clone();
        writer
            .submit_before(false, deadline(), None, move |db| {
                install_worker_guard(db, lane, observing, true);
                Ok(())
            })?
            .wait()
            .await?;
        let result = tokio::task::block_in_place(|| {
            struct Reset;
            impl Drop for Reset {
                fn drop(&mut self) {
                    WORKER_READ_GUARD.with(|guard| *guard.borrow_mut() = None);
                }
            }
            let _reset = Reset;
            WORKER_READ_GUARD.with(|current| *current.borrow_mut() = Some((lane, guard.clone())));
            turn(path, writer, now, lane, pass)
        });
        writer
            .submit_before(false, deadline(), None, |db| {
                db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                Ok(())
            })?
            .wait()
            .await?;
        let observed = guard.0.lock().unwrap();
        ensure!(
            observed.denied.is_empty(),
            "Unexpected worker SQL: {:?}",
            observed.denied
        );
        result
    }

    pub(super) async fn guarded_game_offer_turn(path: &Path, writer: &Writer, now: i64) -> Result<bool> {
        let guard = WorkerSqlGuard::default();
        let offered = guarded_worker_turn(path, writer, now, Lane::GameOpening, &mut None, &guard).await?;
        assert_worker_guard(&guard);
        Ok(offered)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn manual_rebuild_reorders_new_members_without_study_capabilities() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("rebuild.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let (_, higher) = rebuild::fixture(&mut db, now)?;
        db.execute("UPDATE daily_clock SET priority=1", [])?;
        let basis = crate::opening_priority::Basis::current(&db)?.context("priority basis")?;
        let prefix = serde_json::to_string(&[crate::opening_priority::Proof {
            card: higher.clone(),
            parents: Vec::new(),
        }])?;
        crate::opening_priority::publish_prefix(&db, &basis, &prefix, 0, 1)?;
        let dataset = db::dataset(&db)?;
        let before = counts(&db, now)?.context("counts before rebuild")?;
        let request = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let command = serde_json::from_value(json!({"dataset":dataset,"day":day_at(now)?,"request":request}))?;
        rebuild::submit(&mut db, command, true)?;
        let writer = Writer::start(db, None)?;
        let guard = WorkerSqlGuard::default();
        let changed = guarded_worker_turn(&path, &writer, now, Lane::Rebuild, &mut None, &guard).await?;
        assert!(changed);
        assert_worker_guard(&guard);
        fn assert_private_goal_reads_denied(db: &Connection) {
            for column in ["game_line", "summary", "completion_cards"] {
                let sql = format!("SELECT {column} FROM opening_priority");
                let denied = db.prepare(&sql).err().and_then(|error| error.sqlite_error_code());
                assert_eq!(denied, Some(rusqlite::ErrorCode::AuthorizationForStatementDenied), "{sql}");
            }
        }

        writer.foreground(move |db| {
            install_worker_guard(db, Lane::Rebuild, WorkerSqlGuard::default(), true);
            assert_private_goal_reads_denied(db);
            let denied = db.execute("UPDATE daily_day SET opening_charged=opening_charged", []);
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            db.flush_prepared_statement_cache();
            assert_eq!(denied.unwrap_err().sqlite_error_code(), Some(rusqlite::ErrorCode::AuthorizationForStatementDenied));
            Ok(())
        }).await?;
        let after = Database::read(&path)?;
        install_worker_guard(&after, Lane::Rebuild, WorkerSqlGuard::default(), false);
        assert_private_goal_reads_denied(&after);
        after.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        after.flush_prepared_statement_cache();
        let after_counts = counts(&after, now)?.context("counts after rebuild")?;
        for key in ["new", "reviews", "captured", "games", "immediate"] {
            assert_eq!(before[key], after_counts[key], "{key}");
        }
        assert_eq!(order::head(&after, &day_at(now)?)?.unwrap().card, higher);
        assert_eq!(after.query_row("SELECT state FROM queue_rebuild WHERE request=?1", [request], |row| row.get::<_, String>(0))?, "rebuilt");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn opening_add_more_resumes_the_addressed_request_across_slices() -> Result<()> {
        use axum::response::Response;
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use std::sync::atomic::Ordering::SeqCst;

        let files = tempfile::tempdir()?;
        let path = files.path().join("resumable-add-more.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let today = day_at(now)?;
        let dataset = db::dataset(&db)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        for index in 0..42 {
            opening(&db, &format!("Add More repertoire {index}"), &["e2e4", "e7e5", "g1f3"])?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let (target, epoch) = db.query_row(
            "SELECT r.card,r.epoch FROM current_opening_catalog_reply r JOIN cards c ON c.id=r.card
             WHERE c.answers=json_array('g1f3') ORDER BY r.card LIMIT 1",
            [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        crate::opening_priority::join(&db, &target, epoch)?;
        let before_version = clock(&db)?.openings;
        let writer = Writer::start(db, None)?;
        let sql = WorkerSqlGuard::default();
        let fixture = Arc::new(priority::InputExpiryFixture {
            discard_addition_progress: std::env::var_os("TEMPO_TEST_DISCARD_ADD_MORE_PROGRESS").is_some(),
            addition_publication: Some(priority::OrdinaryPublicationGate {
                version: before_version,
                waiting: Default::default(),
                release: Default::default(),
            }),
            ..Default::default()
        });
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let worker = tokio::task::spawn_blocking({
            let writer = writer.clone();
            let fixture = fixture.clone();
            let path = path.clone();
            let sql = sql.clone();
            move || {
                SCHEDULER_SQL_GUARD.with(|slot| slot.replace(Some(sql)));
                SCHEDULER_SQL_LANE.with(|slot| slot.set(Some(Lane::AddNew)));
                priority::INPUT_EXPIRY_FIXTURE.with(|slot| slot.replace(Some(fixture)));
                run(&path, writer, shutdown)
            }
        });
        let runtime = Arc::new(crate::Runtime::new(path.clone(), writer.clone(), None));
        let routes = crate::router(files.path(), 0, runtime);
        async fn send<S>(mut routes: S, request: Request<Body>) -> Result<Value>
        where
            S: axum::ServiceExt<Request<Body>, Response = Response, Error = std::convert::Infallible>,
        {
            let response = routes.call(request).await?;
            let status = response.status();
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            ensure!(status == StatusCode::OK, "Study addition HTTP {status}: {body}");
            Ok(body)
        }
        let send_request = |method, uri: String, body| async {
            let request = Request::builder()
                .method(method).uri(uri).header("host", "127.0.0.1:0")
                .header("content-type", "application/json").body(body)?;
            send(routes.clone(), request).await
        };
        let result = async {
            let mut total = 0;
            for (index, quantity) in [30, 30, 20].into_iter().enumerate() {
                let request = format!("{:032x}", index + 1);
                let envelope = json!({
                    "dataset":dataset, "day":today, "request":request, "kind":"opening", "quantity":quantity
                });
                let submit = || send_request(
                    axum::http::Method::POST, "/api/study/add-new".into(), Body::from(envelope.to_string()),
                );
                let receipt = || send_request(
                    axum::http::Method::GET, format!("/api/study/add-new/{request}?dataset={dataset}"), Body::empty(),
                );
                let before = fixture.addition_expiries.load(SeqCst);
                let staging_before = fixture.addition_stage_expiries.load(SeqCst);
                assert_eq!(submit().await?, json!({"status":"pending"}));
                let started = Instant::now();
                let rejected_stage = if index == 0 {
                    let gate = fixture.addition_publication.as_ref().unwrap();
                    tokio::time::timeout(Duration::from_secs(18), async {
                        while !gate.waiting.load(SeqCst) {
                            let status = receipt().await?;
                            ensure!(status == json!({"status":"pending"}), "Opening Add More settled before the stage gate: {status}");
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                        Ok::<_, anyhow::Error>(())
                    }).await.with_context(|| format!(
                        "Opening Add More restarted before reaching publication ({} input slices, {} stage slices)",
                        fixture.addition_expiries.load(SeqCst), fixture.addition_stage_expiries.load(SeqCst),
                    ))??;
                    assert_eq!(receipt().await?, json!({"status":"pending"}));
                    let read = Database::read(&path)?;
                    let (generation, card): (i64, String) = read.query_row(
                        "SELECT n.generation,n.card_id FROM daily_new n
                         JOIN daily_new_stage s ON s.generation=n.generation
                         JOIN cards c ON c.id=n.card_id
                         WHERE n.day=?1 AND n.kind='opening' AND s.expires IS NOT NULL
                           AND c.repertoire_id<>(SELECT repertoire_id FROM cards WHERE id=?2)
                         ORDER BY n.generation DESC,n.ordinal LIMIT 1",
                        (&today, &target), |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    let changed_card = card.clone();
                    writer.foreground(move |db| {
                        let tx = db.transaction_with_behavior(Immediate)?;
                        let old_version = clock(&tx)?.openings;
                        queue_store::hold_card(&tx, &changed_card, "opening", None)?;
                        ensure!(clock(&tx)?.openings != old_version);
                        tx.commit()?;
                        Ok(())
                    }).await?;
                    gate.release.store(true, SeqCst);
                    Some((generation, card))
                } else {
                    None
                };
                let added = tokio::time::timeout(Duration::from_secs(18), async {
                    loop {
                        let read = Database::read(&path)?;
                        let snapshot = read.unchecked_transaction()?;
                        match add_new::status(&snapshot, &request, &dataset)? {
                            add_new::Reply::Pending => {
                                assert_eq!(day(&snapshot, &today)?.unwrap().opening_limit, total);
                            }
                            add_new::Reply::Added { added } => return Ok::<_, anyhow::Error>(added),
                            _ => anyhow::bail!("Opening addition terminated without a grant"),
                        }
                        drop(snapshot);
                        drop(read);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.context("Opening Add More restarted before completing its request")??;
                assert_eq!(added, quantity);
                assert!(fixture.addition_expiries.load(SeqCst) > before);
                assert!(fixture.addition_stage_expiries.load(SeqCst) > staging_before);
                total += added;
                let accepted = json!({"status":"added", "added":added});
                assert_eq!(receipt().await?, accepted);
                assert_eq!(submit().await?, accepted);
                let read = Database::read(&path)?;
                let day = day(&read, &today)?.unwrap();
                assert_eq!(day.opening_limit, total);
                assert_eq!(lane_size(&read, &day, "opening")?.0, total as i64);
                if let Some((generation, card)) = rejected_stage {
                    assert_ne!(day.opening_head, generation);
                    let selected: bool = read.query_row(
                        "SELECT EXISTS(SELECT 1 FROM daily_new WHERE generation=?1 AND card_id=?2)",
                        (day.opening_head, &card), |row| row.get(0),
                    )?;
                    assert!(!selected, "The staged card was held before publication");
                }
                eprintln!(
                    "Opening Add More {quantity}: {:?}, {} interrupted slices, {} interrupted stage slices",
                    started.elapsed(), fixture.addition_expiries.load(SeqCst) - before,
                    fixture.addition_stage_expiries.load(SeqCst) - staging_before,
                );
            }
            Ok::<_, anyhow::Error>(())
        }.await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        result?;
        assert_worker_guard(&sql);
        let read = Database::read(&path)?;
        let basis = crate::opening_priority::Basis::current(&read)?.context("Missing final priority basis")?;
        let proof = crate::opening_priority::published_prefix(&read, &basis)?.context("Missing final priority proof")?;
        assert!(proof.iter().any(|entry| entry.card == target));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_add_new_publishes_opening_and_tactic_allowances_without_study_state() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("guarded-add-new.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let today = day_at(now)?;
        let dataset = db::dataset(&db)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        opening(&db, "Two opening moves", &["e2e4", "e7e5", "g1f3"])?;
        tactic(&db, "additional-tactic", None)?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let initial = day(&db, &today)?.context("Missing guarded Study day")?;
        let opening_request = "ad000000000000000000000000000001";
        let tactic_request = "ad000000000000000000000000000002";
        for (request, kind, quantity) in [
            (opening_request, "opening", 2),
            (tactic_request, "tactic", 1),
        ] {
            let command = serde_json::from_value(json!({
                "dataset":dataset, "day":today, "request":request, "kind":kind, "quantity":quantity
            }))?;
            assert!(matches!(add_new::submit(&mut db, command, now)?, add_new::Reply::Pending));
        }
        let writer = Writer::start(db, None)?;
        let mut priority = None;
        let read = Database::read(&path)?;
        // Exercise the actual staging statement. The controlled trigger
        // cannot read private Study or use a view as a back door to titles.
        for (lane, table, sql) in [
            (Lane::AddNew, "study_work", "SELECT work FROM study_work WHERE attempt=1"),
            (Lane::AddNew, "cards", "SELECT title FROM cards LIMIT 1"),
            (Lane::TacticAddNew, "catalog_visible_cards", "SELECT title FROM catalog_visible_cards LIMIT 1"),
        ] {
            writer.foreground(move |db| {
                db.execute_batch(&format!(
                    "CREATE TRIGGER test_forbidden_add_new_read AFTER INSERT ON daily_new BEGIN {sql}; END;"
                ))?;
                Ok(())
            }).await?;
            let negative = WorkerSqlGuard::default();
            let denied = guarded_worker_turn(&path, &writer, now, lane, &mut priority, &negative)
                .await.expect_err("Add New staging must reject unrelated reads");
            assert!(
                negative.0.lock().unwrap().denied.iter().any(|event|
                    event.contains(&format!("table_name: {table:?}")) && event.contains("test_forbidden_add_new_read")),
                "expected the forbidden {table} access through the {lane:?} worker: {denied:#}",
            );
            let after_denial = day(&read, &today)?.context("Missing guarded Study day")?;
            assert_eq!((after_denial.opening_limit, after_denial.tactic_limit), (0, 0));
            for (kind, request) in [("opening", opening_request), ("tactic", tactic_request)] {
                assert_eq!(after_denial.head(kind), initial.head(kind));
                assert!(matches!(add_new::status(&read, request, &dataset)?, add_new::Reply::Pending));
            }
            writer.foreground(|db| {
                db.execute_batch("DROP TRIGGER test_forbidden_add_new_read;")?;
                Ok(())
            }).await?;
        }

        let positive = WorkerSqlGuard::default();
        for (lane, request, kind, quantity, allowances) in [
            (Lane::AddNew, opening_request, "opening", 2, (2, 0)),
            (Lane::TacticAddNew, tactic_request, "tactic", 1, (2, 1)),
        ] {
            assert!(guarded_worker_turn(&path, &writer, now, lane, &mut priority, &positive).await?);
            let active = day(&read, &today)?.context("Missing guarded Study day")?;
            assert_eq!((active.opening_limit, active.tactic_limit), allowances);
            assert_ne!(active.head(kind), initial.head(kind));
            assert_eq!(lane_size(&read, &active, kind)?.0, quantity as i64);
            assert!(matches!(add_new::status(&read, request, &dataset)?, add_new::Reply::Added { added } if added == quantity));
        }
        assert_worker_guard(&positive);
        let observed = positive.0.lock().unwrap();
        for lane in [Lane::AddNew, Lane::TacticAddNew] {
            assert!(observed.accessed.contains(&(lane, false)));
            assert!(observed.accessed.contains(&(lane, true)));
        }
        Ok(())
    }

    #[test]
    fn due_and_order_guards_use_published_capture_waiting() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("capture-policy-authorizer.sqlite3");
        let db = Database::init(&path)?;
        crate::capture_recall::restart(&db, "capture", 0)?;
        for card in ["first", "second"] {
            crate::opening_retry::completed(&db, card)?;
        }

        for lane in [Lane::Due, Lane::Order] {
            let negative = WorkerSqlGuard::default();
            install_worker_guard(&db, lane, negative.clone(), false);
            // Controlled negative probe: this was the former direct policy read.
            let direct = db.prepare(
                "SELECT r.card_id FROM capture_recall r
                 WHERE r.after_completion IS NOT NULL AND (
                    SELECT count(*) FROM study_recent_completion c
                    WHERE c.card<>r.card_id AND c.completed>r.after_completion)<3",
            );
            assert!(direct.is_err(), "Direct capture confirmation policy must be denied");
            drop(direct);
            assert!(negative.0.lock().unwrap().denied.iter().any(|event| event.contains("capture_recall")));
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        }

        for completed in [false, true] {
            if completed {
                crate::opening_retry::completed(&db, "third")?;
            }
            for lane in [Lane::Due, Lane::Order] {
                let positive = WorkerSqlGuard::default();
                install_worker_guard(&db, lane, positive.clone(), false);
                assert_eq!(crate::opening_retry::recent(&db)?.len(), if completed { 3 } else { 2 });
                let waiting: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM capture_recall_waiting WHERE card_id='capture')",
                    [], |row| row.get(0),
                )?;
                assert_eq!(waiting, !completed);
                db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                let observed = positive.0.lock().unwrap();
                assert!(observed.reader_checks > 0 && observed.denied.is_empty(),
                    "Published waiting read failed: {:?}", observed.denied);
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_production_scheduler_rolls_over_and_recovers_a_grouped_retry() -> Result<()> {
        use crate::{review, study::Next};
        let files = tempfile::tempdir()?;
        let path = files.path().join("scheduler-authorizer.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let previous = now - 86_400;
        let today = day_at(now)?;
        let book = catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Grouped opening","color":"white","route":{"fen":"","moves":["e2e4","e7e5","g1f3"]}
            }))?,
            None,
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        db.execute("UPDATE new_opening_settings SET tactic_limit=0", [])?;
        prepare_test_day(&mut db, previous)?;
        let dataset = crate::db::dataset(&db)?;
        let next = Next { after: None, dataset: Some(dataset.clone()) };
        let issued = serde_json::to_value(review::next_at(&mut db, next, previous)?.unwrap())?;
        let command = |view: &serde_json::Value, action| serde_json::from_value(json!({
            "dataset":dataset,
            "run":view["opening"]["run"],
            "revision":view["opening"]["revision"],
            "action":action
        }));
        let again = review::opening_command_at(&mut db, command(&issued, json!({"kind":"reveal"}))?, previous)?;
        assert_eq!(again["view"]["opening"]["feedback"]["rating"], "Again");
        let corrected = review::opening_command_at(&mut db, command(&again["view"], json!({
            "kind":"play", "movement":again["view"]["opening"]["guide"],
        }))?, previous)?;
        review::opening_command_at(&mut db, command(&corrected["view"], json!({"kind":"leave"}))?, previous)?;
        // Reconstruct the predecessor's accepted card-level Queue effect.
        let retry: (String, i64) = db.query_row(
            "DELETE FROM opening_route_miss RETURNING card,assessment", [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        queue_store::admit_repeat(&db, &retry.0, retry.1, previous)?;
        // Seed only the predecessor state. Today's real scheduler must carry
        // both this still-issued ungraded lease and the separate accepted Again.
        let other_book = catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Another retained opening","color":"white","route":{"fen":"","moves":["d2d4"]}
            }))?,
            None,
        )?;
        focus::apply(&mut db, serde_json::from_value(json!({
            "action":"start","dataset":dataset,"day":day_at(previous)?,
            "request":"f1000000000000000000000000000006",
            "expected":0,"repertoire":other_book,"line":other_book,"color":"white"
        }))?, previous)?;
        prepare_test_day(&mut db, previous)?;
        let retained = serde_json::to_value(review::next_at(
            &mut db,
            Next { after: None, dataset: Some(dataset.clone()) },
            previous,
        )?.context("Missing predecessor's ungraded lease")?)?;
        let retained_lease: (i64, String) = db.query_row(
            "SELECT work,card_id FROM queue_issued",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_ne!(retained_lease.1, retry.0);
        tactic(&db, "due-tactic", Some(previous - 60))?;
        tactic(&db, "fresh-tactic", None)?;
        let add_request = "f1000000000000000000000000000007";
        let submitted = add_new::submit(&mut db, serde_json::from_value(json!({
            "request":add_request,"day":day_at(previous)?,"dataset":dataset,
            "kind":"tactic","quantity":1
        }))?, previous)?;
        assert!(matches!(submitted, add_new::Reply::Pending));
        db.execute("UPDATE new_opening_settings SET tactic_limit=3", [])?;
        let writer = Writer::start(db, None)?;
        let guard = WorkerSqlGuard::default();
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let worker = tokio::task::spawn_blocking({
            let path = path.clone();
            let writer = writer.clone();
            let guard = guard.clone();
            move || {
                SCHEDULER_SQL_GUARD.with(|current| current.replace(Some(guard)));
                let result = run(&path, writer, shutdown);
                SCHEDULER_SQL_GUARD.with(|current| current.replace(None));
                result
            }
        });
        let verify = async {
            let read = Database::read(&path)?;
            let until_ready = || async {
                tokio::time::timeout(Duration::from_secs(4), async {
                    loop {
                        let available = (|| -> Result<bool> {
                            let Some(plan) = self::day(&read, &today)? else { return Ok(false) };
                            let basis = clock(&read)?;
                            let current_order: bool = read.query_row(
                                "SELECT day=?1 AND basis=revision FROM study_order_state",
                                [&today],
                                |row| row.get::<_, Option<bool>>(0),
                            )?.unwrap_or(false);
                            Ok(plan.openings_ready(&basis) && plan.tactics == Some(basis.tactics)
                                && plan.due_coverage == Some(basis.coverage) && current_order)
                        })();
                        if matches!(available, Ok(true)) {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }).await.context("Guarded production scheduler never published today's order")
            };
            until_ready().await?;
            let staged_due: usize = read.query_row(
                "SELECT count(*) FROM daily_due q JOIN daily_day d
                   ON d.day=q.day AND d.due_head=q.generation
                 WHERE q.day=?1 AND q.card_id='due-tactic'",
                [&today],
                |row| row.get(0),
            )?;
            ensure!(staged_due == 1, "Due worker did not publish the scheduled tactic");
            tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    if matches!(add_new::status(&read, add_request, &dataset)?, add_new::Reply::Expired) {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.context("Add New worker did not settle the predecessor request")??;
            let obligation = read.query_row(
                "SELECT obligation FROM queue_pending WHERE card_id=?1",
                [&retry.0],
                |row| row.get::<_, i64>(0),
            )?;
            ensure!(obligation == retry.1, "The rollover lost the retained Again obligation");
            let active: (i64, String) = read.query_row(
                "SELECT work,card_id FROM queue_issued",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            ensure!(active == retained_lease, "The rollover changed an active ungraded lease");
            let ungraded_card = retained_lease.1.clone();
            let leave = command(&retained, json!({"kind":"leave"}))?;
            writer.foreground(move |db| {
                let accepted = review::opening_command_at(db, leave, now)?;
                ensure!(accepted["view"].is_null(), "The retained lease did not close");
                let learned: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM learning WHERE card_id=?1)",
                    [&ungraded_card],
                    |row| row.get(0),
                )?;
                ensure!(!learned, "Leaving an ungraded retained lease created Learning evidence");
                Ok(())
            }).await?;
            until_ready().await?;
            let focus_revision = serde_json::to_value(focus::status(&read, now)?)?["revision"].clone();
            let focus = serde_json::from_value(json!({
                "action":"start","dataset":dataset,"day":today,"request":"f1000000000000000000000000000005",
                "expected":focus_revision,"repertoire":book,"line":book,"color":"white"
            }))?;
            let focus_day = today.clone();
            writer.foreground(move |db| {
                focus::apply(db, focus, now)?;
                ensure!(!self::day(db, &focus_day)?.unwrap().openings_ready(&clock(db)?));
                Ok(())
            }).await?;
            until_ready().await?;
            let previous_due = self::day(&read, &today)?.unwrap().due_head;
            writer.foreground(|db| opening_catalog_changed(db)).await?;
            until_ready().await?;
            let replacement_due = self::day(&read, &today)?.unwrap().due_head;
            ensure!(replacement_due.is_some() && replacement_due != previous_due);
            let replacement_contains_tactic: bool = read.query_row(
                "SELECT EXISTS(SELECT 1 FROM daily_due
                 WHERE day=?1 AND generation=?2 AND card_id='due-tactic')",
                (&today, replacement_due),
                |row| row.get(0),
            )?;
            ensure!(replacement_contains_tactic, "Due replacement dropped the scheduled tactic");
            let focus_request = "f1000000000000000000000000000005";
            let stop_focus = serde_json::from_value(json!({
                "action":"stop","dataset":dataset,"request":focus_request
            }))?;
            let child: String = read.query_row(
                "SELECT id FROM cards WHERE repertoire_id=?1 AND answers=json_array('g1f3')",
                [&book],
                |row| row.get(0),
            )?;
            let selected = writer.foreground(move |db| {
                let selected = queue_store::select(db, now)?.context("No opening after the focused replan")?;
                queue_store::finish(db, selected.work, false, now)?;
                focus::apply(db, stop_focus, now)?;
                Ok(selected)
            }).await?;
            ensure!(selected.kind == "opening" && selected.card == child
                && selected.opening_pass.as_ref().is_some_and(|pass| pass.targets.iter().any(|(_, card)| card == &child)),
                "Focused order did not offer the exact grouped child: {selected:?}");
            // Drain competing offers through the ordered consumer. The retained Again
            // may become ready at its saved ordinal, or win once other offers run out.
            let target = retry.0.clone();
            let mut delivered = None;
            for _ in 0..8 {
                until_ready().await?;
                let target = target.clone();
                let result = writer.foreground(move |db| {
                    let selected = queue_store::select(db, now)?.context("No offer before the retained Again")?;
                    if selected.card != target {
                        queue_store::finish(db, selected.work, true, now)?;
                        return Ok(None);
                    }
                    let obligation = db.query_row(
                        "SELECT obligation FROM queue_issued WHERE work=?1",
                        [selected.work],
                        |row| row.get::<_, Option<i64>>(0),
                    )?;
                    Ok(Some((selected, obligation)))
                }).await?;
                if result.is_some() {
                    delivered = result;
                    break;
                }
            }
            let (selected, obligation) = delivered.context("The production order never issued the retained Again")?;
            ensure!(obligation == Some(retry.1)
                && selected.opening_pass.as_ref().is_some_and(|pass| pass.targets.iter().any(|(_, card)| card == &retry.0)),
                "The grouped retry lost its exact original target or obligation: {selected:?}, {obligation:?}");
            Ok::<_, anyhow::Error>(())
        }.await;
        stop.send_replace(true);
        worker.await??;
        assert_worker_guard(&guard);
        verify?;
        let observed = guard.0.lock().unwrap();
        for lane in [Lane::Day, Lane::Due, Lane::Tactics, Lane::Openings, Lane::Order] {
            assert!(observed.accessed.contains(&(lane, false)), "Missing reader: {lane:?}");
            assert!(observed.accessed.contains(&(lane, true)), "Missing writer: {lane:?}");
        }
        assert!(observed.accessed.contains(&(Lane::AddNew, false)));
        assert!(observed.accessed.contains(&(Lane::AddNew, true)));
        assert!(observed.due_focus_pending_read, "Due replacement skipped exact Focus pending capture");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_daily_worker_rolls_over_an_interrupted_opening_lease() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("guarded-rollover.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let previous = now - 86_400;
        let today = day_at(now)?;
        opening(&db, "Retained opening", &["e2e4"])?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, previous)?;
        let selected = queue_store::select(&db, previous)?.unwrap();
        queue_store::finish(&db, selected.work, false, previous)?;
        let writer = Writer::start(db, None)?;
        let guard = WorkerSqlGuard::default();
        let mut pass = None;
        guarded_worker_turn(&path, &writer, now, Lane::Day, &mut pass, &guard).await?;
        assert_worker_guard(&guard);
        let db = Database::read(&path)?;
        assert_eq!(clock(&db)?.current_day.as_deref(), Some(today.as_str()));
        assert!(db.query_row(
            "SELECT committed FROM daily_new WHERE day=?1 AND card_id=?2 AND generation=0",
            (&today, &selected.card),
            |row| row.get::<_, bool>(0),
        )?);
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM queue_pending WHERE card_id=?1",
                [&selected.card],
                |row| row.get::<_, usize>(0),
            )?,
            1
        );
        drop(db);
        // Prepare the unrelated lanes through their own production entry
        // points before checking guarded opening/retry order publication.
        for lane in [Lane::Due, Lane::Tactics] {
            tokio::task::block_in_place(|| turn(&path, &writer, now, lane, &mut pass))?;
        }
        guarded_worker_turn(&path, &writer, now, Lane::Openings, &mut pass, &guard).await?;
        guarded_worker_turn(&path, &writer, now, Lane::Order, &mut pass, &guard).await?;
        let resumed = writer
            .submit_before(false, Instant::now() + Duration::from_secs(2), None, move |db| {
                Ok(queue_store::select(db, now)?.expect("retained opening offered after rollover"))
            })?
            .wait()
            .await?;
        assert_eq!(resumed.card, selected.card);
        assert_ne!(resumed.work, selected.work);
        assert_worker_guard(&guard);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retained_generation_zero_answer_is_bounded_and_rebuilds_before_next() -> Result<()> {
        use crate::{review, study::Next};
        use serde_json::{Value, json};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        async fn measure(noise: usize) -> Result<usize> {
            let files = tempfile::tempdir()?;
            let path = files.path().join("retained-opening-lane.sqlite3");
            let mut db = Database::predecessor(&path, 78)?;
            let now = Utc::now().timestamp();
            let key = day_at(now)?;
            opening(&db, "Addressed dependency", &["e2e4", "e7e5", "g1f3"])?;
            while !queue_store::seed_batch(&mut db)? {}
            prepare_test_day(&mut db, now)?;
            let dataset = crate::db::dataset(&db)?;
            let next = || Next {
                after: None,
                dataset: Some(dataset.clone()),
            };
            // Only current Next needs this column while seeding schema 78.
            db.execute_batch("ALTER TABLE study ADD COLUMN comparison INTEGER")?;
            let issued = serde_json::to_value(review::next_at(&mut db, next(), now)?.unwrap())?;
            db.execute_batch("ALTER TABLE study DROP COLUMN comparison")?;
            let command = json!({
                "dataset":dataset, "run":issued["opening"]["run"], "revision":issued["opening"]["revision"],
                "action":{"kind":"play","movement":"e2e4"},
            });
            let fen = chess::fen(&chess::position("")?);
            db.execute(
                "WITH RECURSIVE i(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM i WHERE n<?1)
                 INSERT INTO cards(id,kind,title,color,fen,position_id,answers,opening_retired)
                 SELECT printf('retained-%05d',n),'opening','Retained','white',?2,printf('retained-%05d',n),'[]',1 FROM i",
                (noise, fen),
            )?;
            db.execute(
                "INSERT INTO daily_new(day,card_id,kind,ordinal,availability_version,parents,waiting,committed,generation)
                 SELECT ?1,id,'opening',100,0,'[\"unrelated-parent\"]',1,(id='retained-00000'),0
                 FROM cards WHERE id GLOB 'retained-*'",
                [&key],
            )?;
            drop(db);
            Database::migrate_games(&path)?;
            let mut db = Database::init(&path)?;
            let retained = self::day(&db, &key)?.unwrap();
            assert_eq!(retained.opening_head, 0);
            assert!(retained.openings_ready(&clock(&db)?));

            let steps = Arc::new(AtomicUsize::new(0));
            let count = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    count.fetch_add(1, Relaxed);
                    false
                }),
            );
            let accepted =
                review::opening_command_at(&mut db, serde_json::from_value(command.clone())?, now)?;
            db.progress_handler(0, None::<fn() -> bool>);
            assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Good");
            let measured = steps.load(Relaxed);
            eprintln!(
                "Retained opening Answer with {noise} unrelated rows took {measured} VM steps"
            );
            if noise == 0 {
                assert!(self::day(&db, &key)?.unwrap().openings_ready(&clock(&db)?));
                return Ok(measured);
            }
            assert!(!self::day(&db, &key)?.unwrap().openings_ready(&clock(&db)?));
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM daily_new WHERE card_id GLOB 'retained-*'",
                    [],
                    |row| row.get::<_, usize>(0)
                )?,
                noise + 1,
            );

            let leave = json!({
                "dataset":dataset, "run":accepted["view"]["opening"]["run"],
                "revision":accepted["view"]["opening"]["revision"], "action":{"kind":"leave"},
            });
            review::opening_command_at(&mut db, serde_json::from_value(leave)?, now)?;
            assert!(
                matches!(review::next_at(&mut db, next(), now), Err(error) if error.is::<Preparing>())
            );

            let charge = |db: &Connection| -> Result<(i64, i64)> {
                Ok(db.query_row(
                    "SELECT opening_charged,commitments FROM daily_day WHERE day=?1",
                    [&key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            };
            let before_rebuild = charge(&db)?;
            let child: String = db.query_row(
                "SELECT id FROM active_cards WHERE answers='[\"g1f3\"]'",
                [],
                |row| row.get(0),
            )?;
            let writer = Writer::start(db, None)?;
            let read = Database::read(&path)?;
            let mut pass = None;
            let guard = WorkerSqlGuard::default();
            for _ in 0..(noise / WORKER_UNLOCK_BATCH + 4) {
                if self::day(&read, &key)?
                    .unwrap()
                    .openings_ready(&clock(&read)?)
                {
                    break;
                }
                guarded_worker_turn(&path, &writer, now, Lane::Openings, &mut pass, &guard).await?;
            }
            assert!(
                self::day(&read, &key)?
                    .unwrap()
                    .openings_ready(&clock(&read)?)
            );
            guarded_worker_turn(&path, &writer, now, Lane::Order, &mut pass, &guard).await?;
            assert_worker_guard(&guard);
            assert_eq!(
                read.query_row("SELECT count(*) FROM daily_new WHERE card_id GLOB 'retained-*' AND committed=0", [], |row| row.get::<_, usize>(0))?,
                0,
            );
            assert_eq!(
                read.query_row("SELECT committed FROM daily_new WHERE card_id='retained-00000' AND generation=0", [], |row| row.get::<_, bool>(0))?,
                true,
            );
            assert_eq!(charge(&read)?, before_rebuild);
            assert_eq!(
                read.query_row(
                    "SELECT count(*) FROM daily_new n JOIN daily_day d ON d.day=n.day
                 WHERE n.day=?1 AND n.card_id=?2 AND n.generation=d.opening_new_head
                   AND n.committed=0 AND n.waiting=0",
                    (&key, &child),
                    |row| row.get::<_, usize>(0),
                )?,
                1
            );
            let continuation = next();
            writer
                .submit_before(
                    false,
                    Instant::now() + Duration::from_secs(2),
                    None,
                    move |db| {
                        let before = db.total_changes();
                        let replay: Value =
                            review::opening_command_at(db, serde_json::from_value(command)?, now)?;
                        assert_eq!(replay, accepted);
                        assert_eq!(db.total_changes(), before);
                        let view = review::next_at(db, continuation, now)?.unwrap();
                        assert_eq!(view.kind, "opening");
                        let selected: String = db.query_row(
                            "SELECT target FROM opening_session_run WHERE id=?1",
                            [view.attempt],
                            |row| row.get(0),
                        )?;
                        assert_eq!(selected, child);
                        Ok(())
                    },
                )?
                .wait()
                .await?;
            Ok(measured)
        }

        let small = measure(0).await?;
        let large = measure(2_048).await?;
        eprintln!(
            "Retained generation-zero opening Answer: {small} baseline and {large} with 2,048 unrelated rows"
        );
        assert!(
            large <= small + 1_000,
            "Answer work grew across the retained lane"
        );
        Ok(())
    }

    #[test]
    fn single_daily_statement_is_interrupted_within_its_lane_quantum() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let quantum = Quantum::default();
        quantum.start(Lane::Openings);
        quantum.limit_sql(&db, Instant::now() + READ_BUDGET, None);
        let started = Instant::now();
        let result = db.query_row(
            "WITH RECURSIVE work(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM work WHERE x<500000000)
             SELECT max(x) FROM work",
            [],
            |row| row.get::<_, i64>(0),
        );
        assert_eq!(
            result.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted),
        );
        let elapsed = started.elapsed();
        eprintln!("Oversized SQLite statement yielded its lane after {elapsed:?}");
        assert!(elapsed < Duration::from_millis(250));
        quantum.start(Lane::Openings);
        assert_eq!(db.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))?, 1);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_rotates_tactics_and_order_during_live_opening_capture() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let root = tempfile::tempdir()?;
        let path = root.path().join("daily-fairness.sqlite3");
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let mut db = Database::init(&path)?;
        save_test_opening(&db, "Captured opening", "e2e4")?;
        tactic(&db, "independent-tactic", None)?;
        while !queue_store::seed_batch(&mut db)? {}
        open_day(&mut db, &key, now)?;
        let current = day(&db, &key)?.context("Missing fixture day")?;
        let basis = clock(&db)?;
        prepare_test_due(&mut db, &current, &basis)?;
        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let steps = Arc::new(AtomicUsize::new(0));
        let worker = tokio::task::spawn_blocking({
            let fixture = steps.clone();
            let writer = writer.clone();
            let path = path.clone();
            move || {
                SLOW_LANE_FIXTURE.with(|delay| delay.replace(Some((Lane::Openings, fixture))));
                let outcome = run(&path, writer, shutdown);
                SLOW_LANE_FIXTURE.with(|delay| delay.replace(None));
                outcome
            }
        });
        let verify = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while steps.load(SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.context("Opening work never entered its first slice")?;
            let (captured_openings, revision) = writer.foreground(|db| {
                let captured = clock(db)?.openings;
                save_test_opening(db, "Newer opening basis", "d2d4")?;
                db.execute("UPDATE daily_day SET tactics_version=NULL", [])?;
                let revision: i64 = db.query_row(
                    "UPDATE study_order_state SET revision=revision+1 RETURNING revision",
                    [],
                    |r| r.get(0),
                )?;
                Ok((captured, revision))
            }).await?;
            let started = Instant::now();
            let (clocked, order_basis, progress) = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let db = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let current = day(&db, &key)?.context("Missing Study day")?;
                    let basis: Option<i64> = db.query_row("SELECT basis FROM study_order_state", [], |r| r.get(0))?;
                    let clock = clock(&db)?;
                    let next = match order::head(&db, &key) {
                        Err(error) if error.is::<Preparing>() => None,
                        outcome => outcome?,
                    };
                    if current.tactics == Some(clock.tactics) && basis.is_some_and(|value| value >= revision)
                        && next.is_some_and(|entry| entry.card == "independent-tactic")
                    {
                        break Ok::<_, anyhow::Error>((clock.openings, basis, steps.load(SeqCst)));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("Tactics and prepared order did not advance within one second")??;
            let elapsed = started.elapsed();
            eprintln!("Tactics and prepared order advanced in {elapsed:?} during opening step {progress}/150");
            ensure!(elapsed < Duration::from_secs(1), "Tactics and Order exceeded the one-second target");
            ensure!(clocked > captured_openings, "fixture did not update the captured opening basis");
            ensure!(order_basis.is_some_and(|value| value >= revision), "the observed order predates the fixture update");
            ensure!((1..150).contains(&progress), "Opening must still be performing work");
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let db = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let current = day(&db, &key)?.context("Missing Study day")?;
                    ensure!(current.openings != Some(captured_openings), "the captured stale basis cannot publish");
                    if current.openings_ready(&clock(&db)?) {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.context("The opening lane did not finish from its fresh basis")??;
            ensure!(steps.load(SeqCst) == 150, "the slow lane did not finish all fixture steps");
            Ok::<_, anyhow::Error>(())
        }.await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        verify
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_rotates_tactics_and_order_during_retained_priority_proof() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let files = tempfile::tempdir()?;
        let path = files.path().join("priority-proof-fairness.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        save_test_opening(&db, "Priority opening", "e2e4")?;
        tactic(&db, "independent-tactic", None)?;
        while !queue_store::seed_batch(&mut db)? {}
        open_day(&mut db, &key, now)?;
        let current = day(&db, &key)?.context("Missing Study day")?;
        let basis = clock(&db)?;
        prepare_test_due(&mut db, &current, &basis)?;
        let (card, epoch): (String, i64) = db.query_row(
            "SELECT card,epoch FROM current_opening_catalog_reply",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (goal, _) = crate::opening_priority::join(&db, &card, epoch)?;
        db.execute(
            "INSERT INTO opening_priority_introduction
             SELECT ?1,authoring,introduction_reset,1 FROM daily_clock",
            [&card],
        )?;
        db.execute(
            "UPDATE opening_priority SET summary=(
                SELECT json_object('completion_basis',json_object('authoring',authoring,
                    'introduction_reset',introduction_reset,'schedule_floor',0)) FROM daily_clock
             ), completion_cards=?2 WHERE id=?1",
            (goal, serde_json::to_vec(&vec![card; 150])?),
        )?;

        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let steps = Arc::new(AtomicUsize::new(0));
        let worker = tokio::task::spawn_blocking({
            let fixture = steps.clone();
            let writer = writer.clone();
            let path = path.clone();
            move || {
                crate::opening_priority::PRIORITY_PROOF_FIXTURE.with(|slot| slot.replace(Some(fixture)));
                let outcome = run(&path, writer, shutdown);
                crate::opening_priority::PRIORITY_PROOF_FIXTURE.with(|slot| slot.replace(None));
                outcome
            }
        });
        let verify = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while steps.load(SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.context("The retained opening priority proof was not read")?;
            let (old_openings, revision) = writer.foreground(|db| {
                let old_openings = clock(db)?.openings;
                save_test_opening(db, "Fresh opening basis", "d2d4")?;
                db.execute("UPDATE daily_day SET tactics_version=NULL", [])?;
                let revision: i64 = db.query_row(
                    "UPDATE study_order_state SET revision=revision+1 RETURNING revision",
                    [],
                    |row| row.get(0),
                )?;
                Ok((old_openings, revision))
            }).await?;
            let started = Instant::now();
            let during = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let current = day(&read, &key)?.context("Missing Study day")?;
                    ensure!(current.openings != Some(old_openings), "A stale opening proof published");
                    let published: bool = read.query_row(
                        "SELECT basis>=?1 FROM study_order_state WHERE singleton=1",
                        [revision],
                        |row| Ok(row.get::<_, Option<bool>>(0)?.unwrap_or(false)),
                    )?;
                    if current.tactics == Some(clock(&read)?.tactics)
                        && published
                        && matches!(order::head(&read, &key), Ok(Some(entry)) if entry.card == "independent-tactic")
                    {
                        break Ok::<_, anyhow::Error>(steps.load(SeqCst));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("Tactics and Order did not advance within one second of priority proof validation")??;
            ensure!((1..150).contains(&during), "Tactics and Order waited for priority proof validation");
            eprintln!("Tactics and Order advanced in {:?} during priority proof row {during}/150", started.elapsed());
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let current = day(&read, &key)?.context("Missing Study day")?;
                    ensure!(current.openings != Some(old_openings), "A stale opening proof published");
                    if current.openings_ready(&clock(&read)?) {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.context("The opening lane did not publish its fresh basis")??;
            Ok::<_, anyhow::Error>(())
        }.await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        verify
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_resumes_retained_priority_witness_across_deadlines() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let files = tempfile::tempdir()?;
        let path = files.path().join("priority-proof-resume.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        save_test_opening(&db, "Retained priority goal", "e2e4")?;
        while !queue_store::seed_batch(&mut db)? {}
        open_day(&mut db, &key, now)?;
        let current = day(&db, &key)?.context("Missing Study day")?;
        let initial = clock(&db)?;
        prepare_test_due(&mut db, &current, &initial)?;
        let (card, epoch): (String, i64) = db.query_row(
            "SELECT card,epoch FROM current_opening_catalog_reply", [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (goal, _) = crate::opening_priority::join(&db, &card, epoch)?;
        let basis = crate::opening_priority::Basis::current(&db)?.context("Missing priority basis")?;
        db.execute(
            "INSERT INTO opening_priority_introduction
             SELECT ?1,authoring,introduction_reset,1 FROM daily_clock",
            [&card],
        )?;
        db.execute(
            "UPDATE opening_priority SET state='pending', summary=(
                SELECT json_object('completion_basis',json_object('authoring',authoring,
                    'introduction_reset',introduction_reset,'schedule_floor',0)) FROM daily_clock
             ), completion_cards=?2 WHERE id=?1",
            (goal, serde_json::to_vec(&vec![card; 100])?),
        )?;

        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let steps = Arc::new(AtomicUsize::new(0));
        let deadlines = Arc::new(AtomicUsize::new(0));
        let worker = tokio::task::spawn_blocking({
            let fixture = steps.clone();
            let expiries = deadlines.clone();
            let writer = writer.clone();
            let path = path.clone();
            move || {
                crate::opening_priority::PRIORITY_PROOF_FIXTURE.with(|slot| slot.replace(Some(fixture)));
                crate::opening_priority::PRIORITY_TEST_BUDGET.with(|slot| slot.set(Some(Duration::from_millis(500))));
                crate::opening_priority::PRIORITY_TEST_EXPIRIES.with(|slot| slot.replace(Some(expiries)));
                run(&path, writer, shutdown)
            }
        });
        let verify = async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    ensure!(crate::opening_priority::Basis::current(&read)?.as_ref() == Some(&basis));
                    let state: String = read.query_row(
                        "SELECT state FROM opening_priority WHERE id=?1", [goal], |row| row.get(0),
                    )?;
                    if state == "fulfilled" {
                        ensure!(deadlines.load(SeqCst) >= 2, "The proof did not span multiple deadlines");
                        ensure!((100..125).contains(&steps.load(SeqCst)), "The proof repeated addressed checks");
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.context("The retained priority witness never completed on its stable basis")?
        }.await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        verify
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_publishes_priority_head_and_slots_after_staging_deadlines() -> Result<()> {
        assert_staged_priority_publication(false).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_retries_priority_publication_while_expired_claim_retains_draft() -> Result<()> {
        assert_staged_priority_publication(true).await
    }

    async fn assert_staged_priority_publication(hold_final_writer: bool) -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let files = tempfile::tempdir()?;
        let path = files.path().join("priority-publication-resume.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        opening(&db, "Priority staged opening", &["d2d4", "d7d5", "c2c4", "e7e6", "b1c3"])?;
        while !queue_store::seed_batch(&mut db)? {}
        let (current, _) = prepare_test_tactic_lanes(&mut db, now)?;
        db.execute("UPDATE daily_day SET opening_extra=21 WHERE day=?1", [&key])?;
        let (target, epoch) = db.query_row(
            "SELECT r.card,r.epoch FROM current_opening_catalog_reply r JOIN cards c ON c.id=r.card
             WHERE c.answers='[\"b1c3\"]'", [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        let (goal, _) = crate::opening_priority::join(&db, &target, epoch)?;
        let basis = crate::opening_priority::Basis::current(&db)?.context("Missing priority basis")?;

        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let expiries = Arc::new(AtomicUsize::new(0));
        let final_writer = Arc::new(AtomicUsize::new(0));
        let worker = tokio::task::spawn_blocking({
            let fixture = expiries.clone();
            let final_fixture = final_writer.clone();
            let writer = writer.clone();
            let path = path.clone();
            move || {
                crate::opening_priority::PRIORITY_TEST_BUDGET.with(|slot| slot.set(Some(Duration::from_millis(420))));
                priority::STAGE_EXPIRY_FIXTURE.with(|slot| slot.replace(Some(fixture)));
                if hold_final_writer {
                    priority::FINAL_WRITER_FIXTURE.with(|slot| slot.replace(Some(final_fixture)));
                }
                run(&path, writer, shutdown)
            }
        });
        let verify = async {
            let mut staged_before_publication = None;
            if hold_final_writer {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while final_writer.load(SeqCst) < 1 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.context("The priority stage never reached final admission")?;
                let staged = Database::read(&path)?;
                staged_before_publication = Some(staged.query_row(
                    "SELECT generation FROM daily_new_prefix LIMIT 1", [], |row| row.get::<_, i64>(0),
                )?);
                let (entered, waiting) = tokio::sync::oneshot::channel();
                let (release, gate) = std::sync::mpsc::channel();
                let held = writer.submit(false, move |_| {
                    let _ = entered.send(());
                    gate.recv_timeout(Duration::from_secs(10))?;
                    Ok(())
                })?;
                tokio::time::timeout(Duration::from_secs(5), waiting).await??;
                final_writer.store(2, SeqCst);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while final_writer.load(SeqCst) < 4 {
                        ensure!(!worker.is_finished(), "Priority worker stopped before retrying its expired writer claim");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Ok::<_, anyhow::Error>(())
                }).await.context("Priority did not retry while the expired writer claim remained queued")??;
                ensure!(day(&staged, &key)?.unwrap().opening_head == current.opening_head);
                release.send(())?;
                held.wait().await?;
            }
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let snapshot = read.unchecked_transaction()?;
                    let observed = day(&snapshot, &key)?.context("Missing Study day")?;
                    ensure!(crate::opening_priority::Basis::current(&snapshot)?.as_ref() == Some(&basis));
                    let (allocated, chunks): (i64, i64) = snapshot.query_row(
                        "SELECT count(DISTINCT generation),count(*) FROM daily_new_prefix", [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    ensure!(allocated <= 1, "Priority staging abandoned a partially staged generation");
                    if chunks > 0 && observed.opening_head == current.opening_head {
                        let generation = snapshot.query_row(
                            "SELECT generation FROM daily_new_prefix LIMIT 1", [], |row| row.get::<_, i64>(0),
                        )?;
                        staged_before_publication = Some(generation);
                    }
                    if observed.openings_ready(&clock(&snapshot)?) {
                        ensure!(expiries.load(SeqCst) >= 2, "Publication did not span multiple staging deadlines");
                        ensure!(observed.opening_head > 0 && staged_before_publication == Some(observed.opening_head));
                        let prefix = crate::opening_priority::published_prefix(&snapshot, &basis)?
                            .context("Missing completed priority projection")?;
                        ensure!(prefix.len() == 3 && prefix.last().unwrap().card == target);
                        ensure!(crate::opening_priority::published_through(&snapshot, &basis)? == Some(goal));
                        let selected: Vec<String> = snapshot.prepare(
                            "SELECT card_id FROM daily_new WHERE day=?1 AND generation=?2 AND committed=0 ORDER BY ordinal",
                        )?.query_map((&key, observed.opening_head), |row| row.get(0))?
                            .collect::<rusqlite::Result<_>>()?;
                        ensure!(selected == prefix.iter().map(|entry| entry.card.clone()).collect::<Vec<_>>());
                        if matches!(order::head(&snapshot, &key), Ok(Some(entry)) if entry.card == selected[0]) {
                            return Ok::<_, anyhow::Error>(());
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.context("The stable priority projection never published its staged head and slots")?
        }.await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        verify
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_resumes_ordinary_opening_across_expiry_and_basis_change() -> Result<()> {
        assert_resumable_ordinary_openings(false).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_resumes_repertoire_focus_across_expiry_and_basis_change() -> Result<()> {
        assert_resumable_ordinary_openings(true).await
    }

    async fn assert_resumable_ordinary_openings(focused: bool) -> Result<()> {
        use std::sync::atomic::Ordering::SeqCst;

        let files = tempfile::tempdir()?;
        let path = files.path().join("opening-input-resume.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=2", [])?;
        let position = chess::board_at(&chess::Route {
            fen: String::new(), moves: vec!["e2e4".into()],
        }, 1)?;
        let mut repertoire = None;
        for (index, reply) in chess::legal(&position).into_iter().take(12).enumerate() {
            let mut board = position.clone();
            let movement = chess::parse_move(&board, &reply)?;
            use pgn_reader::shakmaty::Position;
            board.play_unchecked(movement);
            let saved = catalog::save_opening(&db, &catalog::OpeningInput {
                name: format!("Opening scope {index}"), color: "white".into(),
                route: chess::Route { fen: chess::fen(&board), moves: vec!["g1f3".into()] },
                start_at: 0,
            }, repertoire.as_deref())?;
            if focused && repertoire.is_none() {
                repertoire = Some(saved);
            }
        }
        opening(&db, "Unrelated authored opening", &["c2c4"])?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_tactic_lanes(&mut db, now)?;
        if let Some(repertoire) = &repertoire {
            let dataset = crate::db::dataset(&db)?;
            focus::apply(&mut db, focus::Command::Start {
                dataset, request: "0123456789abcdef0123456789abcdef".into(),
                day: key.clone(), expected: 0,
                scope: focus::Scope { repertoire: repertoire.clone(), color: "white".into(), line: None },
            }, now)?;
        }
        let mut expected: HashSet<String> = db.prepare(
            "SELECT id FROM active_cards WHERE kind='opening' AND (?1 IS NULL OR repertoire_id=?1)",
        )?.query_map([&repertoire], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
        ensure!(expected.len() == if focused { 12 } else { 13 });
        let held = expected.iter().min().unwrap().clone();
        expected.remove(&held);
        let basis = clock(&db)?.openings;
        db.execute_batch(
            "CREATE TABLE test_stale_opening_publications (version INTEGER NOT NULL);
             CREATE TRIGGER test_audit_opening_publication AFTER UPDATE OF openings_version ON daily_day
             WHEN NEW.openings_version != (SELECT openings FROM daily_clock WHERE singleton=1)
             BEGIN INSERT INTO test_stale_opening_publications VALUES (NEW.openings_version); END;",
        )?;
        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let expiry = Arc::new(priority::InputExpiryFixture {
            ordinary_publication: Some(priority::OrdinaryPublicationGate {
                version: basis,
                waiting: Default::default(),
                release: Default::default(),
            }),
            ..priority::InputExpiryFixture::default()
        });
        let worker = tokio::task::spawn_blocking({
            let fixture = expiry.clone();
            let writer = writer.clone();
            let path = path.clone();
            move || {
                priority::INPUT_EXPIRY_FIXTURE.with(|slot| slot.replace(Some(fixture)));
                run(&path, writer, shutdown)
            }
        });
        let verify = async {
            let gate = expiry.ordinary_publication.as_ref().unwrap();
            tokio::time::timeout(Duration::from_secs(8), async {
                while !gate.waiting.load(SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("The old opening basis never reached publication")?;
            let old_expiries = expiry.expiries.load(SeqCst);
            ensure!(old_expiries >= 2, "The old basis did not cross multiple expiries");
            let fresh = writer.foreground({
                let key = key.clone();
                move |db| {
                    let tx = db.transaction_with_behavior(Immediate)?;
                    ensure!(day(&tx, &key)?.context("Missing Study day")?.openings != Some(basis));
                    tx.execute("UPDATE daily_day SET opening_extra=21 WHERE day=?1", [&key])?;
                    queue_store::hold_card(&tx, &held, "opening", None)?;
                    let fresh = clock(&tx)?.openings;
                    tx.commit()?;
                    Ok(fresh)
                }
            }).await?;
            ensure!(basis != fresh);
            gate.release.store(true, SeqCst);
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let snapshot = read.unchecked_transaction()?;
                    let current = day(&snapshot, &key)?.context("Missing Study day")?;
                    let stale: i64 = snapshot.query_row("SELECT count(*) FROM test_stale_opening_publications", [], |row| row.get(0))?;
                    ensure!(stale == 0, "An expired opening basis published");
                    if current.openings == Some(fresh) {
                        ensure!(current.opening_head > 0);
                        ensure!(expiry.expiries.load(SeqCst) >= old_expiries + 2, "Fresh basis did not cross multiple expiries");
                        let selected: HashSet<String> = snapshot.prepare(
                            "SELECT card_id FROM daily_new WHERE day=?1 AND generation=?2 AND committed=0",
                        )?.query_map((&key, current.opening_head), |row| row.get(0))?
                            .collect::<rusqlite::Result<_>>()?;
                        ensure!(selected == expected, "Published slots diverged from the fresh opening scope");
                        if matches!(order::head(&snapshot, &key), Ok(Some(entry)) if expected.contains(&entry.card)) {
                            return Ok::<_, anyhow::Error>(());
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }).await.context("Opening input repeatedly expired before publishing the fresh head")?
        }.await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        verify
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_resumes_exact_focus_mid_route_and_discards_replaced_scope() -> Result<()> {
        let files = tempfile::tempdir()?;
        let path = files.path().join("exact-focus-resume.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let save = |db: &Connection, name: &str, moves: [&str; 4]| {
            catalog::save_opening(db, &catalog::OpeningInput {
                name: name.into(), color: "white".into(), start_at: 0,
                route: chess::Route {
                    fen: String::new(),
                    moves: moves.into_iter().cycle().take(128).map(str::to_owned).collect(),
                },
            }, None)
        };
        let old = save(&db, "Exact Focus before switch", ["g1f3", "g8f6", "f3g1", "f6g8"])?;
        let new = save(&db, "Exact Focus after switch", ["b1c3", "b8c6", "c3b1", "c6b8"])?;
        let card = |answer: &str| -> Result<String> {
            Ok(db.query_row(
                "SELECT id FROM active_cards WHERE repertoire_id=?1 AND answers=json_array(?2)",
                (&new, answer), |row| row.get(0),
            )?)
        };
        let first = card("b1c3")?;
        let second = card("c3b1")?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_tactic_lanes(&mut db, now)?;
        db.execute("UPDATE daily_day SET opening_extra=21 WHERE day=?1", [&key])?;
        let dataset = crate::db::dataset(&db)?;
        focus::apply(&mut db, focus::Command::Start {
            dataset: dataset.clone(), request: "123456789abcdef0123456789abcdef0".into(),
            day: key.clone(), expected: 0, scope: focus::Scope {
                repertoire: old.clone(), line: Some(old.clone()), color: "white".into(),
            },
        }, now)?;
        ensure!(focus::scope(&db, &key)?.and_then(|scope| scope.line).as_ref() == Some(&old));
        let old_version = clock(&db)?.openings;

        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let fixture = Arc::new(priority::InputExpiryFixture {
            held_exact_scope: Some(old.clone()),
            ..priority::InputExpiryFixture::default()
        });
        let worker = tokio::task::spawn_blocking({
            let fixture = fixture.clone();
            let writer = writer.clone();
            let path = path.clone();
            move || {
                priority::INPUT_EXPIRY_FIXTURE.with(|slot| slot.replace(Some(fixture)));
                run(&path, writer, shutdown)
            }
        });
        let verify = async {
            let old_plies = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let observed: Vec<_> = fixture.exact_expiries.lock().unwrap().iter()
                        .filter_map(|(line, ply)| (line == &old).then_some(*ply)).collect();
                    if observed.len() == 2 {
                        break observed;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("The old exact Focus never expired mid-route twice")?;
            ensure!(old_plies[0] > 0 && old_plies[0] < old_plies[1] && old_plies[1] < 128,
                "Exact Focus repeated route plies after expiry: {old_plies:?}");

            let new_version = writer.foreground({
                let key = key.clone();
                let new = new.clone();
                move |db| {
                    ensure!(day(db, &key)?.context("Missing Study day")?.openings != Some(old_version));
                    let status = serde_json::to_value(focus::status(db, now)?)?;
                    let expected = status["revision"].as_i64().context("Missing Focus revision")?;
                    focus::apply(db, focus::Command::Start {
                        dataset, request: "fedcba9876543210fedcba9876543210".into(),
                        day: key.clone(), expected, scope: focus::Scope {
                            repertoire: new.clone(), line: Some(new.clone()), color: "white".into(),
                        },
                    }, now)?;
                    ensure!(focus::scope(db, &key)?.and_then(|scope| scope.line).as_ref() == Some(&new));
                    Ok(clock(db)?.openings)
                }
            }).await?;
            ensure!(new_version != old_version);
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let snapshot = read.unchecked_transaction()?;
                    let current = day(&snapshot, &key)?.context("Missing Study day")?;
                    ensure!(current.openings != Some(old_version), "The replaced exact Focus published");
                    if current.openings == Some(new_version) {
                        ensure!(current.opening_head > 0);
                        let slots: Vec<(String, i64, String)> = snapshot.prepare(
                            "SELECT card_id,waiting,parents FROM daily_new
                             WHERE day=?1 AND generation=?2 AND committed=0 ORDER BY ordinal",
                        )?.query_map((&key, current.opening_head), |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                            .collect::<rusqlite::Result<_>>()?;
                        ensure!(slots == vec![
                            (first.clone(), 0, "[]".into()),
                            (second.clone(), 1, serde_json::to_string(&[&first])?),
                        ], "The published slots did not match the replacement exact route");
                        let new_plies: Vec<_> = fixture.exact_expiries.lock().unwrap().iter()
                            .filter_map(|(line, ply)| (line == &new).then_some(*ply)).collect();
                        ensure!(new_plies.len() >= 2 && new_plies[0] <= 12
                            && new_plies.windows(2).all(|pair| pair[0] < pair[1]),
                            "The replacement route did not start fresh and advance: {new_plies:?}");
                        if matches!(order::head(&snapshot, &key), Ok(Some(entry)) if entry.card == first) {
                            eprintln!("Exact Focus expired at old plies {old_plies:?}, replacement plies {new_plies:?}");
                            return Ok::<_, anyhow::Error>(());
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }).await.context("The replacement exact Focus never published its order")?
        }.await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        verify
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_resumes_priority_authored_input_across_expiry_and_basis_change() -> Result<()> {
        use std::sync::atomic::Ordering::SeqCst;

        let files = tempfile::tempdir()?;
        let path = files.path().join("priority-authoring-resume.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        opening(&db, "Priority authored target", &["d2d4", "d7d5", "c2c4", "e7e6", "b1c3"])?;
        for index in 0..10 {
            opening(&db, &format!("Ordinary scope {index}"), &["e2e4"])?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_tactic_lanes(&mut db, now)?;
        let (target, epoch): (String, i64) = db.query_row(
            "SELECT r.card,r.epoch FROM current_opening_catalog_reply r JOIN cards c ON c.id=r.card
             WHERE c.answers='[\"b1c3\"]'", [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        crate::opening_priority::join(&db, &target, epoch)?;
        let basis = crate::opening_priority::Basis::current(&db)?.context("Missing priority basis")?;
        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let expiries = Arc::new(priority::InputExpiryFixture::default());
        let worker = tokio::task::spawn_blocking({
            let fixture = expiries.clone();
            let writer = writer.clone();
            let path = path.clone();
            move || {
                priority::INPUT_EXPIRY_FIXTURE.with(|slot| slot.replace(Some(fixture)));
                run(&path, writer, shutdown)
            }
        });
        let verify = async {
            tokio::time::timeout(Duration::from_secs(8), async {
                while expiries.expiries.load(SeqCst) < 2 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("The authored input did not span two read expiries")?;
            let (fresh, added, final_goal) = writer.foreground(|db| {
                let first: String = db.query_row(
                    "SELECT repertoire FROM opening_catalog_head ORDER BY repertoire,color LIMIT 1",
                    [], |row| row.get(0),
                )?;
                let mut input = catalog::OpeningInput {
                    name: String::new(), color: "white".into(),
                    route: chess::Route { fen: String::new(), moves: vec!["g1f3".into()] },
                    start_at: 0,
                };
                // The new scope precedes every pre-change scope. A stale
                // keyset cursor would skip it even while finishing its scan.
                let mut found = false;
                for serial in 0..4096 {
                    input.name = format!("Fresh authored scope {serial}");
                    if catalog::legacy_opening_id(&catalog::prepare_opening(&input)?, None) < first {
                        found = true;
                        break;
                    }
                }
                ensure!(found, "Fixture could not create a scope before the captured keyset");
                let repertoire = catalog::save_opening(db, &input, None)?;
                let (card, epoch): (String, i64) = db.query_row(
                    "SELECT card,epoch FROM current_opening_catalog_reply
                     WHERE card IN (SELECT id FROM cards WHERE repertoire_id=?1)",
                    [&repertoire], |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let (goal, _) = crate::opening_priority::join(db, &card, epoch)?;
                let fresh = crate::opening_priority::Basis::current(db)?.context("Missing fresh priority basis")?;
                Ok((fresh, card, goal))
            }).await?;
            ensure!(fresh != basis);
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let snapshot = read.unchecked_transaction()?;
                    let current = day(&snapshot, &key)?.context("Missing Study day")?;
                    ensure!(current.openings != Some(basis.openings), "An expired old authored basis published");
                    if current.openings_ready(&clock(&snapshot)?)
                        && let Some(prefix) = crate::opening_priority::published_prefix(&snapshot, &fresh)?
                    {
                        ensure!(expiries.expiries.load(SeqCst) >= 4, "Fresh authored input did not span multiple expiries");
                        ensure!(expiries.compile_expiries.load(SeqCst) >= 2,
                            "Authored prerequisite compilation did not span multiple expiries");
                        ensure!(prefix.len() == 4 && prefix[2].card == target && prefix[3].card == added);
                        ensure!(crate::opening_priority::published_through(&snapshot, &fresh)? == Some(final_goal));
                        let published: usize = snapshot.query_row(
                            "SELECT count(*) FROM daily_new WHERE day=?1 AND generation=?2 AND committed=0
                             AND card_id IN (SELECT value FROM json_each(?3))",
                            (&key, current.opening_head,
                                serde_json::to_string(&prefix.iter().map(|entry| &entry.card).collect::<Vec<_>>())?),
                            |row| row.get(0),
                        )?;
                        ensure!(published == prefix.len(), "The priority proof did not publish its exact slots");
                        if matches!(order::head(&snapshot, &key), Ok(Some(entry)) if entry.card == prefix[0].card) {
                            return Ok::<_, anyhow::Error>(());
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }).await.context("Priority initial authored capture restarted without publishing its order")?
        }.await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        verify
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_rotates_tactics_during_live_due_capture() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let root = tempfile::tempdir()?;
        let path = root.path().join("due-fairness.sqlite3");
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let mut db = Database::init(&path)?;
        tactic(&db, "due-tactic", Some(now - 60))?;
        tactic(&db, "independent-tactic", None)?;
        while !queue_store::seed_batch(&mut db)? {}
        open_day(&mut db, &key, now)?;
        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let steps = Arc::new(AtomicUsize::new(0));
        let worker = tokio::task::spawn_blocking({
            let fixture = steps.clone();
            let writer = writer.clone();
            let path = path.clone();
            move || {
                SLOW_LANE_FIXTURE.with(|delay| delay.replace(Some((Lane::Due, fixture))));
                let outcome = run(&path, writer, shutdown);
                SLOW_LANE_FIXTURE.with(|delay| delay.replace(None));
                outcome
            }
        });
        let verify = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while steps.load(SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.context("Due work never entered its first slice")?;
            writer.foreground(|db| {
                db.execute("UPDATE daily_day SET tactics_version=NULL", [])?;
                Ok(())
            }).await?;
            let started = Instant::now();
            let progress = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let db = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let current = day(&db, &key)?.context("Missing Study day")?;
                    if current.tactics == Some(clock(&db)?.tactics) {
                        ensure!(current.due_head.is_none(), "Due's captured plan should still be preparing");
                        break Ok::<_, anyhow::Error>(steps.load(SeqCst));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("Tactics did not advance within one second during Due work")??;
            eprintln!("Tactics advanced in {:?} during due step {progress}/150", started.elapsed());
            ensure!((1..150).contains(&progress), "Due must still be performing work");
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let db = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let current = day(&db, &key)?.context("Missing Study day")?;
                    if current.due_head.is_some() {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.context("The Due lane did not finish")??;
            ensure!(steps.load(SeqCst) == 150, "the slow lane did not finish all fixture steps");
            Ok::<_, anyhow::Error>(())
        }.await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        verify
    }

    #[test]
    fn due_staging_abandons_the_old_day_between_chunks_without_publishing_it() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("due-rollover.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        for index in 0..65 {
            tactic(&db, &format!("rollover-{index:02}"), Some(now - 86_400))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let today = day(&db, &key)?.context("Missing prepared day")?;
        let original = today.due_head;
        let coverage = clock(&db)?.coverage;
        let rows = due_rows(&db, &today)?;
        assert_eq!(rows.len(), 65);
        let generation = reserve_due_generation(&mut db, &key)?.context("Missing Due stage")?;
        let basis = DueBasis { coverage, generation };
        assert!(stage_current_due(&mut db, &today, basis, 0, &rows[..BATCH], now)?);
        let tomorrow = now + 86_400;
        let before = db.total_changes();
        assert!(!stage_current_due(&mut db, &today, basis, BATCH, &rows[BATCH..], tomorrow)?);
        assert_eq!(db.total_changes(), before);
        open_day(&mut db, &day_at(tomorrow)?, tomorrow)?;
        let before = db.total_changes();
        assert!(!stage_current_due(&mut db, &today, basis, BATCH, &rows[BATCH..], now)?);
        assert_eq!(db.total_changes(), before);
        assert_eq!(day(&db, &key)?.context("Missing retained day")?.due_head, original);
        let written: usize = db.query_row(
            "SELECT count(*) FROM daily_due WHERE day=?1 AND generation=?2",
            (&key, generation), |row| row.get(0),
        )?;
        assert_eq!(written, BATCH);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_reclaims_abandoned_due_before_capture_and_outlives_poisoned_focus() -> Result<()> {
        due_recovery_with_unavailable_focus(FocusFailure::OversizedRoute).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_publishes_due_before_slow_focus_finishes() -> Result<()> {
        due_recovery_with_unavailable_focus(FocusFailure::SlowExactCards).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_publishes_due_during_slow_later_exact_focus_reads() -> Result<()> {
        due_recovery_with_unavailable_focus(FocusFailure::SlowExactPending).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_publishes_due_when_repertoire_focus_pending_sql_interrupts() -> Result<()> {
        due_recovery_with_unavailable_focus(FocusFailure::InterruptedRepertoirePending).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_publishes_due_through_oversized_repeated_legal_replies() -> Result<()> {
        due_recovery_with_unavailable_focus(FocusFailure::RepeatedLegalReplies).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_fences_late_grouping_before_publishing_due() -> Result<()> {
        due_recovery_with_unavailable_focus(FocusFailure::SlowGrouped).await
    }

    #[derive(Clone, Copy)]
    enum FocusFailure {
        OversizedRoute,
        SlowExactCards,
        SlowExactPending,
        InterruptedRepertoirePending,
        RepeatedLegalReplies,
        SlowGrouped,
    }

    async fn due_recovery_with_unavailable_focus(failure: FocusFailure) -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        let fixture = tempfile::tempdir()?;
        let path = fixture.path().join("due-focus-recovery.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        save_test_opening(&db, "Focused line", "e2e4")?;
        let (line, repertoire): (String, String) = db.query_row(
            "SELECT id,repertoire_id FROM active_opening_routes",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        for index in 0..130 {
            tactic(&db, &format!("due-{index:03}"), Some(now - 86_400))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let original = day(&db, &key)?.context("Missing fixture day")?;
        let rows = due_rows(&db, &original)?;
        assert_eq!(rows.len(), 130);
        let abandoned = reserve_due_generation(&mut db, &key)?.context("Missing abandoned stage")?;
        for (index, batch) in rows.chunks(BATCH).enumerate() {
            stage_due(&mut db, &original, abandoned, index * BATCH, batch)?;
        }
        let dataset = crate::db::dataset(&db)?;
        focus::apply(
            &mut db,
            focus::Command::Start {
                dataset,
                request: "0123456789abcdef0123456789abcdef".into(),
                day: key.clone(),
                expected: 0,
                scope: focus::Scope {
                    repertoire,
                    color: "white".into(),
                    line: (!matches!(
                        failure,
                        FocusFailure::InterruptedRepertoirePending | FocusFailure::RepeatedLegalReplies
                    )).then_some(line.clone()),
                },
            },
            now,
        )?;
        assert!(focus::scope(&db, &key)?.is_some());
        if matches!(failure, FocusFailure::OversizedRoute) {
            db.execute(
                "UPDATE openings SET canonical_route=printf('%*s',?2,'')||canonical_route WHERE id=?1",
                (&line, catalog::MAX_PUBLISHED_ROUTE_BYTES + 1),
            )?;
        }
        if matches!(failure, FocusFailure::RepeatedLegalReplies) {
            let answers = format!("[{}\"e2e4\"]", "\"e2e4\",".repeat(65_536));
            db.execute("UPDATE cards SET answers=?1 WHERE kind='opening'", [&answers])?;
            // Keep the existing addressed Order input eligible. The injected
            // legacy bytes must reach grouping, independently of recomputing intake.
            db.execute_batch(
                "UPDATE daily_new SET availability_version=(
                    SELECT availability_version FROM prepared_queue WHERE card_id=daily_new.card_id
                 ) WHERE kind='opening';
                 UPDATE daily_day SET openings_version=(SELECT openings FROM daily_clock);",
            )?;
        }
        if matches!(failure, FocusFailure::SlowGrouped) {
            db.execute("UPDATE daily_day SET openings_version=(SELECT openings FROM daily_clock)", [])?;
        }
        db.execute("UPDATE daily_clock SET coverage=coverage+1", [])?;

        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let captures = Arc::new(AtomicUsize::new(0));
        let focus_steps = Arc::new(AtomicUsize::new(0));
        let focus_release = Instant::now() + Duration::from_secs(5);
        let worker = tokio::task::spawn_blocking({
            let captures = captures.clone();
            let focus_steps = focus_steps.clone();
            let path = path.clone();
            let writer = writer.clone();
            move || {
                DUE_CAPTURE_FIXTURE.with(|fixture| fixture.replace(Some(captures)));
                match failure {
                    FocusFailure::SlowExactCards => {
                        SLOW_FOCUS_FIXTURE.with(|fixture| fixture.replace(Some((focus_release, focus_steps))));
                    }
                    FocusFailure::SlowExactPending => {
                        LATE_FOCUS_FIXTURE.with(|fixture| fixture.replace(Some(LateFocusFixture::Slow(focus_release, focus_steps))));
                    }
                    FocusFailure::InterruptedRepertoirePending => {
                        LATE_FOCUS_FIXTURE.with(|fixture| fixture.replace(Some(LateFocusFixture::Interrupt(focus_steps))));
                    }
                    FocusFailure::SlowGrouped => {
                        LATE_FOCUS_FIXTURE.with(|fixture| fixture.replace(Some(LateFocusFixture::Grouped(focus_release, focus_steps))));
                    }
                    FocusFailure::OversizedRoute | FocusFailure::RepeatedLegalReplies => {}
                }
                let outcome = run(&path, writer, shutdown);
                DUE_CAPTURE_FIXTURE.with(|fixture| fixture.replace(None));
                SLOW_FOCUS_FIXTURE.with(|fixture| fixture.replace(None));
                LATE_FOCUS_FIXTURE.with(|fixture| fixture.replace(None));
                outcome
            }
        });
        let verify = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                let snapshot = read.unchecked_transaction()?;
                let current = day(&snapshot, &key)?.context("Missing Study day")?;
                ensure!(current.due_head != Some(abandoned), "an abandoned stage became visible");
                if current.due_coverage == Some(clock(&snapshot)?.coverage) {
                    let published = current.due_head.context("Missing replacement Due head")?;
                    ensure!(published > abandoned, "Due did not publish a replacement generation");
                    let due_rows: usize = snapshot.query_row(
                        "SELECT count(*) FROM daily_due WHERE day=?1 AND generation=?2",
                        (&key, published),
                        |row| row.get(0),
                    )?;
                    ensure!(due_rows == rows.len(), "replacement Due omitted captured rows");
                    let order = order::published_order(&snapshot, &key)?.context("Missing replacement Order")?;
                    ensure!(order.unavailable_openings && order.empty, "unavailable Focus published offers");
                    ensure!(matches!(
                        order::head(&snapshot, &key),
                        Err(error) if error.is::<Preparing>()
                    ), "unavailable Focus did not report Preparing");
                    if !matches!(failure, FocusFailure::OversizedRoute | FocusFailure::RepeatedLegalReplies) {
                        ensure!(focus_steps.load(Relaxed) > 0 && Instant::now() < focus_release,
                            "the Due head must publish while Focus capture is delayed or interrupted");
                    }
                    break;
                }
                drop(snapshot);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if matches!(failure, FocusFailure::SlowExactPending | FocusFailure::SlowGrouped) {
                // The artificial input delay exceeds Due's optional budget.
                // Ordinary Order must still recover this valid Focus itself.
                loop {
                    let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    if let Ok(Some(entry)) = order::head(&read, &key)
                        && entry.kind == "opening"
                        && entry.opening_pass.is_some()
                    {
                        ensure!(Instant::now() >= focus_release);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            if matches!(failure, FocusFailure::RepeatedLegalReplies) {
                writer.foreground(|db| {
                    db.execute("UPDATE cards SET answers=json_array('e2e4','d2d4') WHERE kind='opening'", [])?;
                    Ok(())
                }).await?;
                loop {
                    let read = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    if let Ok(Some(entry)) = order::head(&read, &key)
                        && entry.kind == "opening"
                        && entry.opening_pass.is_some()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                writer.foreground(move |db| {
                    let view = review::next_at(db, Next { after: None, dataset: None }, now)?
                        .context("Missing recovered focused exercise")?;
                    let command = serde_json::from_value(serde_json::json!({
                        "dataset": view.dataset, "run": view.attempt, "revision": 0,
                        "action": {"kind": "play", "movement": "d2d4"}
                    }))?;
                    let receipt = review::opening_command_at(db, command, now)?;
                    ensure!(
                        receipt["view"]["opening"]["feedback"]["rating"] == "Good",
                        "a valid authored alternative was lost"
                    );
                    Ok(())
                }).await?;
            }
            Ok::<_, anyhow::Error>(())
        }).await;
        stop.send_replace(true);
        worker.await??;
        writer.close();
        verify.context("Due did not publish during unavailable Focus")??;
        assert_eq!(captures.load(Relaxed), 1, "stale cleanup repeated the Due capture");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_worker_publishes_current_order_during_slow_due_and_refills_its_window() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        let root = tempfile::tempdir()?;
        let path = root.path().join("due-order-fairness.sqlite3");
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let mut db = Database::init(&path)?;
        for index in 0..65 {
            tactic(&db, &format!("due-{index:02}"), Some(now - 86_400))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let original_due = day(&db, &key)?.context("Missing prepared day")?.due_head;
        db.execute("UPDATE daily_clock SET coverage=coverage+1", [])?;
        let writer = Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let steps = Arc::new(AtomicUsize::new(0));
        let worker = tokio::task::spawn_blocking({
            let fixture = steps.clone();
            let writer = writer.clone();
            let path = path.clone();
            move || {
                SLOW_LANE_FIXTURE.with(|delay| delay.replace(Some((Lane::Due, fixture))));
                let outcome = run(&path, writer, shutdown);
                SLOW_LANE_FIXTURE.with(|delay| delay.replace(None));
                outcome
            }
        });

        let verify = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while steps.load(SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.context("Due capture never entered its first slice")?;
            let revision: i64 = writer.foreground(|db| {
                let settings = queue_store::new_opening_settings(db)?;
                queue_store::save_new_opening_settings(db, crate::queue::UpdateNewOpeningSettings {
                    dataset: settings.dataset,
                    revision: settings.revision,
                    paused: !settings.paused,
                    tactics_paused: None,
                    ordering: settings.ordering,
                    opening_limit: None,
                    tactic_limit: None,
                })?;
                db.query_row("SELECT revision FROM study_order_state", [], |row| row.get(0)).map_err(Into::into)
            }).await?;
            let start = Instant::now();
            let progress = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let db = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let basis: Option<i64> = db.query_row("SELECT basis FROM study_order_state", [], |row| row.get(0))?;
                    if basis.is_some_and(|basis| basis >= revision) {
                        assert_eq!(day(&db, &key)?.context("Missing Study day")?.due_head, original_due);
                        assert_eq!(order::head(&db, &key)?.context("Missing independent order")?.card, "due-00");
                        break Ok::<_, anyhow::Error>(steps.load(SeqCst));
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("Order did not advance within one second while Due was active")??;
            ensure!((1..150).contains(&progress), "Due must still be performing work");
            eprintln!("Order advanced in {:?} during Due slice {progress}/150", start.elapsed());

            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let db = Database::read_with_busy_timeout(&path, Duration::ZERO)?;
                    let day = day(&db, &key)?.context("Missing Study day")?;
                    if day.due_head != original_due && day.due_coverage == Some(clock(&db)?.coverage) {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("Replacement Due snapshot did not publish")??;
            for index in 0..65 {
                let selected = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let issued = writer.foreground(move |db| {
                            let selection = match queue_store::select(&db, now) {
                                Err(error) if error.is::<Preparing>() => return Ok(None),
                                result => result?,
                            };
                            let selection = selection.context("Published window reported false empty")?;
                            queue_store::finish(&db, selection.work, true, now)?;
                            Ok(Some(selection.card))
                        }).await?;
                        if let Some(card) = issued { break Ok::<_, anyhow::Error>(card) }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }).await.context("Prepared order did not refill")??;
                assert_eq!(selected, format!("due-{index:02}"));
            }
            Ok::<_, anyhow::Error>(())
        }.await;
        stop.send_replace(true);
        worker.await??;
        verify
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daily_preparation_requires_canonical_routes_only_for_the_opening_lane() -> Result<()> {
        let root = tempfile::tempdir()?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        for canonical in [true, false] {
            let path = root.path().join(format!("canonical-{canonical}.sqlite3"));
            let mut db = Database::init(&path)?;
            save_test_opening(&db, "Fixture", "e2e4")?;
            tactic(&db, "independent-tactic", None)?;
            if !canonical {
                db.execute("UPDATE openings SET canonical_route=NULL", [])?;
            } else {
                db.execute("UPDATE openings SET route='unused historical payload'", [])?;
            }
            while !queue_store::seed_batch(&mut db)? {}
            open_day(&mut db, &key, now)?;
            let writer = Writer::start(db, None)?;
            let mut priority = None;
            let opening = tokio::task::block_in_place(|| {
                turn(&path, &writer, now, Lane::Openings, &mut priority)
            });
            if canonical {
                assert!(opening?);
            } else {
                assert!(
                    opening
                        .expect_err("original route must not prepare openings")
                        .is::<Preparing>()
                );
            }
            assert!(tokio::task::block_in_place(|| {
                turn(&path, &writer, now, Lane::Tactics, &mut priority)
            })?);
            let db = Database::read(&path)?;
            let day = day(&db, &key)?.context("Missing current Study day")?;
            let clock = clock(&db)?;
            assert_eq!(day.openings_ready(&clock), canonical);
            assert_eq!(day.tactics, Some(clock.tactics));
        }
        Ok(())
    }

    #[test]
    fn retained_opening_order_uses_only_published_route_availability() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("retained-order.sqlite3");
        let mut db = Database::predecessor(&path, 76)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        save_test_opening(&db, "Fixture", "e2e4")?;
        tactic(&db, "independent-tactic", Some(now - 60))?;
        db.execute("UPDATE learning SET last_at=?1 WHERE card_id='independent-tactic'", [now - 7*86400])?;
        db.execute(
            "INSERT INTO learning
             SELECT id,5,3,?1,?2 FROM active_cards WHERE kind='opening'",
            (now - 7*86400, now - 60),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let read_order = |db: &Connection| -> Result<(bool, i64, i64)> {
            Ok(db.query_row(
                "SELECT opening_unavailable,
                        (SELECT COUNT(*) FROM study_order_entry WHERE generation=s.head AND kind='opening'),
                        (SELECT COUNT(*) FROM study_order_entry WHERE generation=s.head AND kind='tactic')
                 FROM study_order_state s",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        };
        assert_eq!(read_order(&db)?, (false, 1, 1));

        // Model a retained order already published before Catalog made
        // canonical availability authoritative for all consumers.
        db.execute("UPDATE openings SET canonical_route=NULL", [])?;
        let tactic_version = day(&db, &key)?.unwrap().tactics;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        let retained_day = day(&db, &key)?.unwrap();
        assert!(!retained_day.openings_ready(&clock(&db)?));
        assert_eq!(retained_day.tactics, tactic_version);
        assert!(matches!(queue_store::select(&db, now), Err(error) if error.is::<Preparing>()));

        // The Catalog reader now addresses the current publication head and
        // membership directly. Remove its canonical payload while preserving
        // the original archived route, which must not become a fallback.
        db.execute("UPDATE openings SET canonical_route=NULL", [])?;
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM openings WHERE route IS NOT NULL AND canonical_route IS NULL)",
            [], |row| row.get::<_, bool>(0),
        )?);
        // Schema 108 fenced the Due generation. Publish its owner projection
        // before checking Order against the deliberately unavailable route.
        let current_day = day(&db, &key)?.unwrap();
        let current_clock = clock(&db)?;
        prepare_test_due(&mut db, &current_day, &current_clock)?;
        order::prepare_test(&mut db, now)?;
        assert_eq!(read_order(&db)?, (true, 0, 1));
        assert_eq!(order::head(&db, &key)?.unwrap().card, "independent-tactic");
        // A retained payload alone is also insufficient when its publication
        // membership has been withdrawn. Keep the active reply and canonical
        // payload intact while removing just the current route membership.
        db.execute("UPDATE openings SET canonical_route=route", [])?;
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        order::prepare_test(&mut db, now)?;
        assert_eq!(read_order(&db)?, (false, 1, 1));
        assert_eq!(db.execute(
            "DELETE FROM opening_catalog_line WHERE (repertoire,color,generation) IN
                (SELECT repertoire,color,generation FROM opening_catalog_head)", [],
        )?, 1);
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM openings WHERE canonical_route IS NOT NULL)
                AND EXISTS(SELECT 1 FROM active_cards WHERE kind='opening')",
            [], |row| row.get::<_, bool>(0),
        )?);
        db.execute("UPDATE study_order_state SET basis=NULL", [])?;
        order::prepare_test(&mut db, now)?;
        assert_eq!(read_order(&db)?, (true, 0, 1));
        assert_eq!(order::head(&db, &key)?.unwrap().card, "independent-tactic");
        Ok(())
    }

    #[test]
    fn stopping_during_opening_projection_retires_the_lane_without_hiding_other_errors()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("projection-stop.sqlite3");
        let mut db = Database::init(&path)?;
        save_test_opening(&db, "Fixture", "e2e4")?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        open_day(&mut db, &key, now)?;
        let day = day(&db, &key)?.context("Missing current Study day")?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let rows = opening_rows(&db, &day, &clock(&db)?)?;
        shutdown.send_replace(true);
        let error = rows
            .compile(|| *stop.borrow())
            .err()
            .context("The projection ran after shutdown")?;
        assert!(error.is::<OpeningProjectionExpired>());
        finish_stopping_lane(Lane::Openings, error)?;

        let invalid = SavedLine {
            repertoire: "fixture".into(),
            color: "white".into(),
            route: crate::chess::Route {
                fen: String::new(),
                moves: vec![],
            },
            start_at: 0,
        };
        let error =
            daily_openings::compile_openings(&[invalid], &[], Projection::Prerequisites, || false)
                .err()
                .context("Invalid projection was accepted")?;
        assert!(finish_stopping_lane(Lane::Openings, error).is_err());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_reports_a_failed_claimed_preparation_cleanup() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("cleanup.sqlite3");
        let db = Database::init(&path)?;
        assert_eq!(
            db.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get::<_, String>(0))?,
            "delete"
        );
        db.busy_timeout(Duration::from_secs(1))?;
        tactic(&db, "retired", None)?;
        db.execute_batch(
            "INSERT INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode)
             VALUES('2024-01-01',0,0,0,0,'standard');
             INSERT INTO daily_due(day,generation,card_id,kind,ordinal,schedule_version)
             VALUES('2024-01-01',1,'retired','tactic',0,1);",
        )?;
        // Open the observation connection before a writer can hold a pending lock.
        let mut probe = Database::open_with_busy_timeout(&path, Duration::ZERO)?;
        let mut reader = Database::open(&path)?;
        let hold = reader.transaction()?;
        assert_eq!(
            hold.query_row("SELECT COUNT(*) FROM daily_due", [], |r| r.get::<_, i64>(0))?,
            1
        );
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (writer, thread) = Writer::start_joinable(db, None, stop.clone())?;
        let cleanup_writer = writer.clone();
        let cleanup = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(reclaim_preparation(
                Preparation::Required(&cleanup_writer, &stop),
                "2024-01-04".into(),
                0,
                &RefCell::new(None),
            ));
        });

        let claimed = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match probe.transaction_with_behavior(Immediate) {
                    Ok(transaction) => transaction.rollback()?,
                    Err(error)
                        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) =>
                    {
                        return Ok::<_, anyhow::Error>(());
                    }
                    Err(error) => return Err(error.into()),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        shutdown.send_replace(true);
        let cleanup = cleanup.await;
        writer.close();
        let stopped =
            tokio::task::spawn_blocking(move || thread.join().expect("writer panicked")).await;
        claimed??;
        cleanup?;
        let stopped = stopped?;
        assert!(
            stopped
                .unwrap_err()
                .to_string()
                .contains("Claimed database write failed during shutdown")
        );

        hold.rollback()?;
        assert_eq!(
            reader.query_row("SELECT COUNT(*) FROM daily_due", [], |r| r.get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    fn save_test_opening(db: &Connection, name: &str, movement: &str) -> Result<()> {
        let opening = catalog::prepare_opening(&catalog::OpeningInput {
            name: name.into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: vec![movement.into()],
            },
        })?;
        catalog::apply_opening(db, &opening, None, false)?;
        Ok(())
    }

    #[test]
    fn midnight_next_waits_for_worker_and_carryover_does_not_scan_learned_retries() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };
        let mut measured = Vec::new();
        for size in [10, 10_000] {
            let directory = tempfile::tempdir()?;
            let mut db = Database::init(&directory.path().join("midnight.sqlite3"))?;
            let now = 1_798_720_200;
            let tomorrow = now + 86_400;
            tactic(&db, "carried", None)?;
            db.execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
                 INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 SELECT printf('retry-%05d',i),'tactic','Retry','white',?2,printf('retry-%05d',i),'[\"e2e4\"]' FROM n",
                (size,chess::fen(&chess::position("")?)),
            )?;
            db.execute(
                "INSERT INTO learning SELECT id,1,1,?1,?1 FROM cards WHERE id<>'carried'",
                [tomorrow + 86_400],
            )?;
            db.execute(
                "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation) SELECT card_id,kind,availability_version,100000,0,42
                 FROM prepared_queue WHERE card_id<>'carried'",
                [],
            )?;
            db.execute(
                "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation) SELECT card_id,kind,availability_version,0,0,NULL
                 FROM prepared_queue WHERE card_id='carried'",
                [],
            )?;
            while !queue_store::seed_batch(&mut db)? {}
            prepare_test_day(&mut db, now)?;
            db.flush_prepared_statement_cache();
            let count = Arc::new(AtomicUsize::new(0));
            let steps = Arc::clone(&count);
            db.progress_handler(
                1,
                Some(move || {
                    steps.fetch_add(1, Relaxed);
                    false
                }),
            );
            let before = db.total_changes();
            let first_next = review::next_at(
                &mut db,
                Next {
                    after: None,
                    dataset: None,
                },
                tomorrow,
            );
            db.progress_handler(0, None::<fn() -> bool>);
            let next_steps = count.load(Relaxed);
            assert!(matches!(first_next,Err(error) if error.is::<Preparing>()));
            assert_eq!(
                db.total_changes(),
                before,
                "First Next cannot create or charge a day"
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM queue_pending", [], |r| r
                    .get::<_, i64>(0))?,
                size + 1
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM queue_issued", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            assert!(day(&db, &day_at(tomorrow)?)?.is_none());

            // This is the real day-opening operation used by the background
            // worker. Learned retries cannot contribute introduction carryover.
            count.store(0, Relaxed);
            let steps = Arc::clone(&count);
            db.progress_handler(
                1,
                Some(move || {
                    steps.fetch_add(1, Relaxed);
                    false
                }),
            );
            open_day(&mut db, &day_at(tomorrow)?, tomorrow)?;
            db.progress_handler(0, None::<fn() -> bool>);
            let carry_steps = count.load(Relaxed);
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM daily_new WHERE day=?1 AND committed=1",
                    [day_at(tomorrow)?],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            assert_eq!(
                db.query_row(
                    "SELECT card_id FROM daily_new WHERE day=?1",
                    [day_at(tomorrow)?],
                    |r| r.get::<_, String>(0)
                )?,
                "carried"
            );
            prepare_test_day(&mut db, tomorrow)?;
            let issued = review::next_at(
                &mut db,
                Next {
                    after: None,
                    dataset: None,
                },
                tomorrow,
            )?
            .unwrap();
            assert_eq!(
                crate::study_store::test_attempt_card(&db, issued.attempt)?,
                "carried"
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM queue_pending", [], |r| r
                    .get::<_, i64>(0))?,
                size
            );
            measured.push((next_steps, carry_steps));
        }
        assert!(
            measured[1].0 <= measured[0].0 + 50,
            "Midnight Next scanned retry backlog: {measured:?}"
        );
        assert!(
            measured[1].1 <= measured[0].1 + 50,
            "Day carryover scanned retry backlog: {measured:?}"
        );
        eprintln!("Midnight Next/carry VM steps for 10 and 10,000 retries: {measured:?}");
        Ok(())
    }

    #[test]
    fn shutdown_interrupts_an_in_progress_daily_capture() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("capture-stop.sqlite3");
        drop(Database::init(&path)?);
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let db = capture_before(&path, Instant::now() + READ_BUDGET, Some(&stop))?;
        let mut query = db.prepare(
            "WITH RECURSIVE numbers(n) AS (SELECT 0 UNION ALL
             SELECT n+1 FROM numbers WHERE n<100000) SELECT n FROM numbers",
        )?;
        let mut rows = query.query([])?;
        assert_eq!(rows.next()?.unwrap().get::<_, i64>(0)?, 0);
        shutdown.send_replace(true);
        let result = loop {
            match rows.next() {
                Ok(Some(_)) => continue,
                result => break result,
            }
        };
        assert_eq!(
            result.unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_daily_worker_retires_queued_day_before_claim() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("daily-stop.sqlite3");
        let mut db = Database::init(&path)?;
        while !queue_store::seed_batch(&mut db)? {}
        assert!(clock(&db)?.current_day.is_none());
        let writer = Writer::start(db, None)?;
        let (entered, holding) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let foreground = writer.submit(false, move |_| {
            entered.send(()).unwrap();
            held.recv_timeout(Duration::from_secs(10))?;
            Ok(())
        })?;
        holding.await?;

        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let planner_path = path.clone();
        let planner_writer = writer.clone();
        let mut planner =
            tokio::task::spawn_blocking(move || run(&planner_path, planner_writer, stop));
        tokio::time::timeout(Duration::from_secs(3), async {
            while writer.queued_background() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        shutdown.send_replace(true);
        let stopped = tokio::time::timeout(Duration::from_secs(1), &mut planner).await;
        release.send(())?;
        foreground.wait().await?;
        stopped.context("Daily preparation failed to retire queued work on shutdown")???;
        // Drain any retained proposal, then check that it made no change.
        writer.submit(true, |_| Ok(()))?.wait().await?;
        assert!(clock(&Database::read(&path)?)?.current_day.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_forecast_socket_leaves_required_preparation_and_http_study_available()
    -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = tempfile::tempdir()?;
        let database = root.path().join("held.sqlite3");
        let mut db = Database::init(&database)?;
        let now = Utc::now().timestamp();
        tactic(&db, "review", Some(now - 1))?;
        tactic(&db, "introduction", None)?;
        save_test_opening(&db, "initial opening", "e2e4")?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now - 86_400)?;
        let writer = Writer::start(db, None)?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let _forecast = daily_forecast::start(database.clone(), writer.clone(), stop.clone())?;
        let socket = database.with_extension("dq").join("forecast.sock");
        let mut held = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(stream) = tokio::net::UnixStream::connect(&socket).await {
                    break stream;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        // An incomplete message holds the optional physical slot.
        held.write_u32(200).await?;
        held.write_all(b"{").await?;
        let planner_path = database.clone();
        let planner_writer = writer.clone();
        let planner = tokio::task::spawn_blocking(move || run(&planner_path, planner_writer, stop));
        let app = std::sync::Arc::new(crate::Runtime::new(
            database.clone(),
            writer.clone(),
            Some(crate::uploads::Staging::start(&database)?),
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let router = crate::router(Path::new("."), port, app);
        let server = tokio::spawn(async move { axum::serve(listener, router).await });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()?;
        let base = format!("http://127.0.0.1:{port}/api/study");
        let verify = async {
            let ready = || async {
                tokio::time::timeout(Duration::from_secs(4), async {
                    loop {
                        let response = client.get(format!("{base}/counts")).send().await?;
                        if response.status().is_success() {
                            let view: Value = response.json().await?;
                            if view["day"] == day_at(now)? && view["preparing"] == false {
                                return Ok::<_, anyhow::Error>(());
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                })
                .await?
            };
            ready().await?;
            writer
                .submit(false, |db| {
                    save_test_opening(db, "authored during hold", "d2d4")
                })?
                .wait()
                .await?;
            ready().await?;
            let read = Database::read(&database)?;
            let clock = clock(&read)?;
            ensure!(
                day(&read, &day_at(now)?)?.is_some_and(|day| day.openings == Some(clock.openings)),
                "Required openings did not observe the edit"
            );
            let mut next = json!({"after":null});
            let mut seen = HashSet::new();
            for _ in 0..3 {
                ready().await?;
                let card: Value = client
                    .post(format!("{base}/next"))
                    .json(&next)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                let attempt = card["attempt"].as_i64().context("Missing Study attempt")?;
                let rooted = card["activity_mode"] == "opening_line";
                let target = if rooted {
                    "opening".to_owned()
                } else {
                    crate::study_store::test_attempt_card(&read, attempt)?
                };
                let (path, answer) = if rooted {
                    let guide = card["opening"]["guide"].as_str().context("Missing introduction guide")?;
                    ("opening-line", json!({"run":card["attempt"],"dataset":card["dataset"],
                      "revision":card["opening"]["revision"],"action":{"kind":"play","movement":guide}}))
                } else {
                    ("answer", json!({"attempt":card["attempt"],"dataset":card["dataset"],"played":"e2e4"}))
                };
                let deliver = || async {
                    let reply: Value = client.post(format!("{base}/{path}")).json(&answer)
                        .send().await?.error_for_status()?.json().await?;
                    Ok::<_, anyhow::Error>(reply)
                };
                let accepted = deliver().await?;
                let rating = if rooted { &accepted["view"]["opening"]["feedback"]["rating"] } else { &accepted["rating"] };
                ensure!(rating == "Good", "{target} {accepted}");
                ensure!(deliver().await? == accepted, "Answer replay changed the result");
                if rooted {
                    let view = &accepted["view"];
                    client.post(format!("{base}/opening-line"))
                        .json(&json!({"run":view["attempt"],"dataset":view["dataset"],
                            "revision":view["opening"]["revision"],"action":{"kind":"leave"}}))
                        .send().await?.error_for_status()?;
                }
                seen.insert(target);
                next = json!({"after":if rooted { Value::Null } else { card["attempt"].clone() },"dataset":card["dataset"]});
            }
            ensure!(
                seen == ["opening", "review", "introduction"]
                    .map(String::from)
                    .into(),
                "Prepared work differed: {seen:?}"
            );
            ensure!(
                tokio::time::timeout(Duration::from_millis(30), held.read_u8())
                    .await
                    .is_err(),
                "Forecast handoff did not stay held"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        drop(held);
        shutdown.send_replace(true);
        server.abort();
        planner.await??;
        verify
    }

    #[tokio::test]
    async fn forecast_ticket_publishes_and_replays_exact_evidence() -> Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("ticket.sqlite3");
        let mut db = Database::init(&database)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=1", [])?;
        save_test_opening(&db, "first", "e2e4")?;
        save_test_opening(&db, "second", "d2d4")?;
        while !queue_store::seed_batch(&mut db)? {}
        let now = Utc::now().timestamp();
        prepare_test_day(&mut db, now)?;
        let fallback = peek(&db, now)?.unwrap().0;
        let writer = Writer::start(db, None)?;
        tokio::task::spawn_blocking(move || {
            use crate::daily_forecast::Delivery;
            let claim = || {
                forecast::claim_today(
                    &database,
                    &writer,
                    daily_forecast::PROFILE,
                    Instant::now() + Duration::from_secs(2),
                    None,
                )
            };
            let work = claim()?.expect("work");
            assert!(claim()?.is_none());
            let better = work
                .request
                .cards
                .iter()
                .find(|id| **id != fallback)
                .unwrap()
                .to_owned();
            let scores = [
                (fallback, Score::Unscored),
                (better.clone(), Score::Estimated { probability: 1.0 }),
            ]
            .into();
            let result = Response {
                profile: work.request.profile,
                basis: work.request.basis,
                scores,
                succeeded: true,
            };
            // A redelivery resumes the persisted cursor after a partial apply.
            let ticket = work.ticket.clone();
            let staged_outcome = result.clone();
            let staged_first = better.clone();
            writer.forecast(Instant::now() + Duration::from_secs(2), None, move |db| {
                forecast::stage_first_rank(db, &ticket, &staged_outcome, staged_first)
            })?;
            let read = Database::read(&database)?;
            assert!(clock(&read)?.last_order.is_none());
            assert_ne!(peek(&read, now)?.unwrap().0, better);
            drop(read);
            let submit = |result| {
                forecast::submit(&database, &writer, work.ticket.clone(), result, now, None)
            };
            assert_eq!(submit(result.clone())?, Delivery::Published);
            let read = Database::read(&database)?;
            assert_eq!(peek(&read, now)?.unwrap().0, better);
            assert_eq!(submit(result.clone())?, Delivery::Published);
            let different = Response {
                succeeded: false,
                scores: BTreeMap::new(),
                ..result
            };
            assert_eq!(submit(different)?, Delivery::Invalid);
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    #[test]
    fn ordinary_opening_publication_cannot_read_private_forecast_progress() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("ordinary-opening.sqlite3"))?;
        save_test_opening(&db, "opening", "e2e4")?;
        while !queue_store::seed_batch(&mut db)? {}
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        open_day(&mut db, &key, now)?;
        let clock = clock(&db)?;
        let day = day(&db, &key)?.unwrap();
        let input = openings(&db, &day, &clock)?;
        let draft = input.draft(clock.openings, &input.ordered(None), "standard");
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read {
                table_name: "forecast_claim",
                ..
            }
            | AuthAction::Read {
                table_name: "daily_day",
                column_name: "forecast_finished" | "order_staged",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        activate_new(&mut db, &day, &draft)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM daily_new", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_forecast_capture_consumes_only_the_optional_daily_claim() -> Result<()> {
        let root = tempfile::tempdir()?;
        let database = root.path().join("failed-forecast.sqlite3");
        let mut db = Database::init(&database)?;
        save_test_opening(&db, "opening", "e2e4")?;
        while !queue_store::seed_batch(&mut db)? {}
        let now = Utc::now().timestamp();
        prepare_test_day(&mut db, now)?;
        let fallback = peek(&db, now)?.unwrap().0;
        // The forecast captures the bounded stored payload of a published route.
        // Poison that payload after the fallback order has been published.
        assert_eq!(
            db.execute(
                "UPDATE openings SET canonical_route='{}' WHERE canonical_route IS NOT NULL",
                []
            )?,
            1
        );
        let writer = Writer::start(db, None)?;
        tokio::task::spawn_blocking(move || -> Result<()> {
            let claim = || {
                forecast::claim_today(
                    &database,
                    &writer,
                    daily_forecast::PROFILE,
                    Instant::now() + Duration::from_secs(2),
                    None,
                )
            };
            let failure = claim()
                .err()
                .context("Forecast unexpectedly materialized")?;
            assert!(
                failure
                    .downcast_ref::<serde_json::Error>()
                    .is_some_and(serde_json::Error::is_data),
                "{failure:#}"
            );
            assert!(
                claim()?.is_none(),
                "The failed capture must consume today's forecast"
            );
            let read = Database::read(&database)?;
            assert_eq!(
                read.query_row("SELECT outcome FROM forecast_claim", [], |row| row
                    .get::<_, String>(0))?,
                "without_rank"
            );
            assert_eq!(peek(&read, now)?.unwrap().0, fallback);
            Ok(())
        })
        .await?
    }

    const CLEANUP_DAY: &str = "2026-11-28";

    fn cleanup_fixture(db: &mut Connection, cards: usize) -> Result<()> {
        let tx = db.transaction()?;
        tx.execute(
            "WITH RECURSIVE card(n) AS (
                SELECT 1 UNION ALL SELECT n+1 FROM card WHERE n<?1
             )
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id)
             SELECT printf('card%05d',n),'opening','Fixture','white','fixture',printf('position%05d',n),'[]','fixture'
             FROM card",
            [cards],
        )?;
        tx.execute_batch(
            "INSERT INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode,due_head)
             VALUES ('2026-11-24',0,0,20,20,'maia',NULL),
                    ('2026-11-25',0,0,20,20,'maia',NULL),
                    ('2026-11-26',0,0,20,20,'maia',NULL),
                    ('2026-11-27',0,0,20,20,'maia',1),
                    ('2026-11-28',0,0,20,20,'maia',2);
             UPDATE daily_clock SET current_day='2026-11-28', due_generation=2,
                 last_order_day='2026-11-25';",
        )?;
        tx.commit()?;
        Ok(())
    }

    fn assert_protected_cleanup_is_bounded(populate: &str) -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        let mut counts = Vec::new();
        for size in [100, 10_000] {
            let root = tempfile::tempdir()?;
            let mut db = Database::init(&root.path().join("prune.sqlite3"))?;
            cleanup_fixture(&mut db, size)?;
            // Keep the same day rows in both fixtures so prune has no other work.
            db.execute(
                "DELETE FROM daily_day WHERE day IN ('2026-11-24','2026-11-26')",
                [],
            )?;
            db.execute_batch(populate)?;
            let before = db.total_changes();
            let steps = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&steps);
            db.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Relaxed);
                    false
                }),
            );
            let result = prune(&db, CLEANUP_DAY, None);
            db.progress_handler(0, None::<fn() -> bool>);
            result?;
            assert_eq!(db.total_changes(), before);
            counts.push(steps.load(Relaxed));
        }
        eprintln!("prune VM steps for 100 and 10,000 protected rows: {counts:?}");
        assert!(
            counts[1] <= 1_024 && counts[1] <= counts[0] + 64,
            "{counts:?}"
        );
        Ok(())
    }

    #[test]
    fn prune_seeks_past_published_due_rows() -> Result<()> {
        assert_protected_cleanup_is_bounded(
            "INSERT INTO daily_due SELECT '2026-11-28',2,id,kind,rowid,0 FROM cards",
        )
    }

    #[test]
    fn prune_seeks_past_saved_opening_order() -> Result<()> {
        assert_protected_cleanup_is_bounded(
            "INSERT INTO daily_opening_order SELECT '2026-11-25',id,rowid FROM cards",
        )
    }

    #[tokio::test]
    async fn old_day_cleanup_pages_blocked_history_and_releases_writer_for_answer() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        let mut vm_steps = Vec::new();
        let mut cursors = Vec::new();
        for size in [32, 2_048] {
            let root = tempfile::tempdir()?;
            let path = root.path().join("old-day-cleanup.sqlite3");
            let mut db = Database::init(&path)?;
            let now = Utc::now().timestamp();
            tactic(&db, "cleanup-tactic", None)?;
            open_day(&mut db, &day_at(now)?, now)?;
            db.execute(
                "WITH RECURSIVE days(n) AS (
                   SELECT 0 UNION ALL SELECT n+1 FROM days WHERE n+1<?1
                 )
                 INSERT INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode)
                 SELECT date('2000-01-01','+'||n||' days'),0,0,0,0,'standard' FROM days",
                [size],
            )?;
            db.execute(
                "INSERT INTO daily_new_stage(generation,day,kind)
                 SELECT rowid,day,'opening' FROM daily_day WHERE day<'2010-01-01'",
                [],
            )?;
            db.execute(
                "INSERT INTO daily_day(day,cutoff,high_water,opening_limit,tactic_limit,mode)
                 VALUES('2010-01-01',0,0,0,0,'standard')",
                [],
            )?;
            crate::study_store::issue(&db, Some(("cleanup-tactic", "tactic")))?;
            let attempt = crate::study_store::current(&db)?.context("Missing issued tactic")?;
            let writer = Writer::start(db, None)?;
            let cleanup = writer.submit(false, |db| {
                let before = db.total_changes();
                let count = Arc::new(AtomicUsize::new(0));
                let meter = count.clone();
                db.progress_handler(1, Some(move || {
                    meter.fetch_add(1, Relaxed);
                    false
                }));
                let after = prune(db, CLEANUP_DAY, None);
                db.progress_handler(0, None::<fn() -> bool>);
                Ok((after?, count.load(Relaxed), db.total_changes() - before))
            })?;
            let accepted = writer.foreground(move |db| {
                review::answer(db, AnswerIntentV1 {
                    attempt: attempt.attempt,
                    dataset: attempt.dataset,
                    action: AnswerAction::Play("e2e4".into()),
                })
            }).await?;
            assert_eq!(serde_json::to_value(accepted)?["rating"], "Good");
            let (after, steps, writes) = cleanup.wait().await?;
            vm_steps.push(steps);
            cursors.push((after, writes));

            if size == 32 && let Some(after) = cursors.last().and_then(|(after, _)| after.clone()) {
                writer.foreground(move |db| {
                    let persisted = |day: &str| -> Result<bool> {
                        Ok(db.query_row(
                            "SELECT EXISTS(SELECT 1 FROM daily_day WHERE day=?1)",
                            [day],
                            |row| row.get(0),
                        )?)
                    };
                    assert!(persisted("2010-01-01")?);
                    let next = prune(db, CLEANUP_DAY, Some(&after))?.context("Missing second page")?;
                    assert_eq!(next, "2000-02-01");
                    assert!(prune(db, CLEANUP_DAY, Some(&next))?.is_none());
                    assert!(!persisted("2010-01-01")?);
                    assert!(persisted("2000-01-01")?);
                    assert_eq!(
                        db.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| row.get::<_, i64>(0))?,
                        0
                    );
                    Ok(())
                }).await?;
            }
            writer.close();
        }
        eprintln!("Old-day Cleanup SQLite VM steps for 32 and 2,048 blocked days: {vm_steps:?}");
        assert!(vm_steps[1] <= vm_steps[0] + 64, "{vm_steps:?}");
        assert_eq!(cursors, vec![(Some("2000-01-16".into()), 0); 2]);
        Ok(())
    }

    fn retained_cleanup_rows(db: &Connection) -> Result<Vec<String>> {
        let mut stmt = db.prepare(
            "SELECT json_array('due',day,generation,card_id,kind,ordinal,schedule_version)
               FROM daily_due WHERE day='2026-11-27' OR (day='2026-11-28' AND generation=2)
             UNION ALL
             SELECT json_array('rank',day,card_id,ordinal) FROM daily_opening_order
               WHERE day IN ('2026-11-25','2026-11-27','2026-11-28')
             UNION ALL
             SELECT json_array('day',day,due_head,due_coverage) FROM daily_day
               WHERE day IN ('2026-11-25','2026-11-27','2026-11-28')
             UNION ALL
             SELECT json_array('clock',current_day,last_order_day,due_generation) FROM daily_clock
             ORDER BY 1",
        )?;
        Ok(stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn cleanup_counts(db: &Connection) -> Result<[u64; 4]> {
        Ok(db.query_row(
            "SELECT (SELECT count(*) FROM daily_due),
                    (SELECT count(*) FROM daily_opening_order),
                    (SELECT count(*) FROM daily_new),
                    (SELECT count(*) FROM daily_day)",
            [],
            |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?]),
        )?)
    }

    #[test]
    fn prune_reclaims_both_ranges_with_one_budget_per_table() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("mixed.sqlite3"))?;
        cleanup_fixture(&mut db, 30)?;
        db.execute_batch(
            "INSERT INTO daily_due
             SELECT d.day,1,c.id,c.kind,c.rowid,0 FROM daily_day d CROSS JOIN cards c
             WHERE d.day IN ('2026-11-24','2026-11-27','2026-11-28');
             INSERT INTO daily_due SELECT '2026-11-28',2,id,kind,rowid,0 FROM cards;
             INSERT INTO daily_opening_order
             SELECT d.day,c.id,c.rowid FROM daily_day d CROSS JOIN cards c;
             INSERT INTO daily_new(day,card_id,kind,ordinal,availability_version,parents,waiting,committed)
             SELECT '2026-11-26',id,kind,rowid,0,'[]',0,0 FROM cards;",
        )?;

        let retained = retained_cleanup_rows(&db)?;
        assert_eq!(cleanup_counts(&db)?, [120, 150, 30, 5]);
        for expected in [[96, 126], [72, 102], [60, 90], [60, 90]] {
            let before = cleanup_counts(&db)?;
            let writes = db.total_changes();
            prune(&db, CLEANUP_DAY, None)?;
            let after = cleanup_counts(&db)?;
            assert_eq!(&after[..2], &expected);
            assert!(before.into_iter().zip(after).all(|(a, b)| a - b <= 24));
            assert!(db.total_changes() - writes <= 128);
            assert_eq!(retained_cleanup_rows(&db)?, retained);
        }
        assert_eq!(cleanup_counts(&db)?, [60, 90, 0, 3]);

        db.execute("UPDATE daily_clock SET last_order_day=NULL", [])?;
        prune(&db, CLEANUP_DAY, None)?;
        assert_eq!(cleanup_counts(&db)?, [60, 66, 0, 3]);
        prune(&db, CLEANUP_DAY, None)?;
        assert_eq!(cleanup_counts(&db)?, [60, 60, 0, 2]);
        Ok(())
    }

    #[test]
    fn prune_preserves_due_builds_and_reservation_reclaims_interrupted_work() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("interrupted.sqlite3");
        let mut db = Database::init(&path)?;
        let now = 1_795_867_200;
        for index in 0..=BATCH {
            tactic(&db, &format!("due-{index}"), Some(now))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        open_day(&mut db, CLEANUP_DAY, now)?;
        let draft = day(&db, CLEANUP_DAY)?.unwrap();
        let rows = due_rows(&db, &draft)?;
        assert_eq!(rows.len(), BATCH + 1);

        let first = reserve_due_generation(&mut db, CLEANUP_DAY)?.unwrap();
        stage_due(&mut db, &draft, first, 0, &rows[..BATCH])?;
        prune(&db, CLEANUP_DAY, None)?;
        assert_eq!(cleanup_counts(&db)?[0], BATCH as u64);
        assert_eq!(day(&db, CLEANUP_DAY)?.unwrap().due_head, None);
        stage_due(&mut db, &draft, first, BATCH, &rows[BATCH..])?;
        let coverage = clock(&db)?.coverage;
        activate_due(&db, CLEANUP_DAY, first, coverage)?;

        // A coverage change starts another build while the first head still serves.
        db.execute("UPDATE daily_clock SET coverage=coverage+1", [])?;
        let abandoned = reserve_due_generation(&mut db, CLEANUP_DAY)?.unwrap();
        stage_due(&mut db, &draft, abandoned, 0, &rows[..BATCH])?;
        stage_due(&mut db, &draft, abandoned, BATCH, &rows[BATCH..])?;
        drop(db);

        let mut db = Database::init(&path)?;
        let generation_count = |db: &Connection, generation| -> Result<usize> {
            Ok(db.query_row(
                "SELECT count(*) FROM daily_due WHERE day=?1 AND generation=?2",
                (CLEANUP_DAY, generation),
                |row| row.get(0),
            )?)
        };
        prune(&db, CLEANUP_DAY, None)?;
        assert_eq!(generation_count(&db, first)?, BATCH + 1);
        assert_eq!(generation_count(&db, abandoned)?, BATCH + 1);
        assert_eq!(reserve_due_generation(&mut db, CLEANUP_DAY)?, None);
        assert_eq!(generation_count(&db, abandoned)?, 1);
        assert_eq!(reserve_due_generation(&mut db, CLEANUP_DAY)?, None);
        assert_eq!(generation_count(&db, abandoned)?, 0);

        let replacement = reserve_due_generation(&mut db, CLEANUP_DAY)?.unwrap();
        assert!(replacement > abandoned);
        stage_due(&mut db, &draft, replacement, 0, &rows[..BATCH])?;
        prune(&db, CLEANUP_DAY, None)?;
        assert_eq!(generation_count(&db, first)?, BATCH + 1);
        assert_eq!(generation_count(&db, replacement)?, BATCH);
        stage_due(&mut db, &draft, replacement, BATCH, &rows[BATCH..])?;
        activate_due(&db, CLEANUP_DAY, replacement, coverage + 1)?;
        assert_eq!(day(&db, CLEANUP_DAY)?.unwrap().due_head, Some(replacement));
        for _ in 0..3 {
            prune(&db, CLEANUP_DAY, None)?;
        }
        assert_eq!(generation_count(&db, first)?, 0);
        assert_eq!(generation_count(&db, replacement)?, BATCH + 1);
        assert_eq!(day(&db, CLEANUP_DAY)?.unwrap().due_head, Some(replacement));
        Ok(())
    }

    fn opening(db: &Connection, name: &str, moves: &[&str]) -> Result<()> {
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: name.to_owned(),
                color: "white".to_owned(),
                start_at: 0,
                route: chess::Route {
                    fen: chess::fen(&chess::position("")?),
                    moves: moves
                        .iter()
                        .map(|movement| (*movement).to_owned())
                        .collect(),
                },
            },
            None,
        )?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn priority_reaches_goal_65_and_does_not_regress_on_worker_restart() -> Result<()> {
        use crate::opening_priority::{self, Basis};
        let root = tempfile::tempdir()?;
        let path = root.path().join("priority-restart.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        db.execute("UPDATE new_opening_settings SET opening_limit=3", [])?;
        opening(&db, "leading ordinary candidate", &["a2a3"])?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;

        // All route cards arrive after the original availability cutoff.
        opening(
            &db,
            "missed gambit",
            &["d2d4", "d7d5", "c2c4", "e7e6", "b1c3"],
        )?;
        db.execute_batch("WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<64)
            INSERT INTO cards (id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version)
            SELECT 'unknown-'||i,'opening','Unknown','white','','unknown-'||i,'[\"a2a3\"]',
                'unknown','version' FROM ids")?;
        let tx = db.transaction()?;
        let initial = tx.total_changes();
        tx.execute(
            "INSERT INTO opening_priority(target,reply_epoch)
                    SELECT card,epoch FROM current_opening_catalog_reply
                    WHERE card LIKE 'unknown-%' ORDER BY card",
            [],
        )?;
        assert_eq!(tx.total_changes() - initial, 64);
        let target: String =
            tx.query_row("SELECT id FROM cards WHERE answers='[\"b1c3\"]'", [], |r| {
                r.get(0)
            })?;
        let epoch = crate::opening_catalog::reply_epoch(&tx, &target)?.unwrap();
        let (goal, created) = opening_priority::join(&tx, &target, epoch)?;
        assert!(created);
        assert_eq!(goal, 65);
        tx.commit()?;
        let writer = Writer::start(db, None)?;
        let mut pass = None;
        tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::Openings, &mut pass))?;
        tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::Openings, &mut pass))?;
        let read = Database::read(&path)?;
        let basis = Basis::current(&read)?.unwrap();
        let prefix = opening_priority::published_prefix(&read, &basis)?.unwrap();
        assert_eq!(prefix.len(), 3);
        assert_eq!(prefix.last().unwrap().card, target);
        let state = opening_priority::status(&read, goal)?.unwrap();
        assert_eq!(state["state"], "pending");
        assert_eq!(state["progress"]["remaining"], 3);
        drop(read);

        let mut restarted = None;
        tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::Openings, &mut restarted))?;
        let read = Database::read(&path)?;
        assert_eq!(
            opening_priority::published_prefix(&read, &basis)?,
            Some(prefix.clone())
        );
        let tx_order = read.query_row(
            "SELECT card_id FROM daily_new WHERE day=?1 AND kind='opening' ORDER BY ordinal LIMIT 1",
            [&basis.day], |r| r.get::<_,String>(0))?;
        assert_eq!(tx_order, prefix[0].card);
        drop(read);

        let dataset = db::dataset(&Database::read(&path)?)?;
        let command = serde_json::from_value::<add_new::Command>(json!({
            "request":"0123456789abcdef0123456789abcdef","day":basis.day,"dataset":dataset,
            "kind":"opening","quantity":1
        }))?;
        writer
            .submit(false, move |db| add_new::submit(db, command, now))?
            .wait()
            .await?;
        tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::AddNew, &mut None))?;
        let read = Database::read(&path)?;
        let generation = day(&read, &basis.day)?.unwrap().opening_head;
        assert!(generation > 0);
        drop(read);

        let first = writer
            .submit(false, move |db| {
                let day = day(db, &day_at(now)?)?.unwrap();
                prepare_test_due(db, &day, &clock(db)?)?;
                let first = open_study(db)?.expect("priority opening");
                assert_eq!(introduction(&serde_json::to_value(&first)?), "d2d4");
                answer_and_next(db, first, "d2d4")
            })?
            .wait()
            .await?;
        // Only the blocked first page is visited between Answer and Next.
        let mut interleaved = None;
        tokio::task::block_in_place(|| {
            turn(&path, &writer, now, Lane::Openings, &mut interleaved)
        })?;
        writer
            .submit(false, move |db| {
                let mut issued = first;
                for movement in ["c2c4", "b1c3"] {
                    let current = issued.take().expect("priority Study card");
                    assert_eq!(introduction(&serde_json::to_value(&current)?), movement);
                    issued = answer_and_next(db, current, movement)?;
                }
                assert_eq!(
                    introduction(&serde_json::to_value(issued.unwrap())?),
                    "a2a3"
                );
                opening(db, "unrelated authoring before housekeeping", &["h2h3"])?;
                assert!(opening_priority::roots(db, 64)?[0].witnessed);
                Ok(())
            })?
            .wait()
            .await?;
        assert_eq!(
            day(&Database::read(&path)?, &basis.day)?
                .unwrap()
                .opening_head,
            generation
        );
        let mut refreshed = None;
        tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::Openings, &mut refreshed))?;
        tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::Openings, &mut refreshed))?;
        let read = Database::read(&path)?;
        assert_eq!(
            opening_priority::status(&read, goal)?.unwrap()["state"],
            "fulfilled"
        );
        Ok(())
    }

    fn open_study(db: &mut Connection) -> Result<Option<crate::study::Review>> {
        order::prepare_test(db, Utc::now().timestamp())?;
        // The Queue tests consume one selected target at a time. Drive the real
        // exercise's context through its commands before inspecting that target.
        // Context replay and recall are not additional Queue selections.
        for _ in 0..chess::MAX_PLIES * 2 {
            let Some(issued) = review::next(
                db,
                Next {
                    after: None,
                    dataset: None,
                },
            )?
            else {
                return Ok(None);
            };
            let view = serde_json::to_value(&issued)?;
            if view["activity_mode"] != "opening_line"
                || matches!(
                    view["opening"]["role"].as_str(),
                    Some("teach" | "scheduled")
                )
            {
                return Ok(Some(issued));
            }
            let action = match view["opening"]["phase"].as_str() {
                Some("accepted") => json!({"kind":"advance"}),
                Some("prompt")
                    if matches!(view["opening"]["role"].as_str(), Some("show" | "replay")) =>
                {
                    json!({"kind":"replay"})
                }
                Some("prompt") if view["opening"]["role"] == "recall" => {
                    let movement: String = db.query_row(
                        "SELECT json_extract(exercise,'$.steps[' || ?2 || '].movement')
                         FROM opening_session_run WHERE id=?1",
                        (
                            view["opening"]["run"].as_i64().unwrap(),
                            view["opening"]["index"].as_i64().unwrap(),
                        ),
                        |row| row.get(0),
                    )?;
                    json!({"kind":"play","movement":movement})
                }
                _ => anyhow::bail!("Unexpected context state {view}"),
            };
            opening_action(db, &view, action)?;
        }
        anyhow::bail!("Opening context did not reach its one selected target")
    }

    fn opening_action(db: &mut Connection, issued: &Value, action: Value) -> Result<Value> {
        let command = serde_json::from_value(json!({
            "dataset":issued["dataset"], "run":issued["opening"]["run"],
            "revision":issued["opening"]["revision"], "action":action
        }))?;
        Ok(review::opening_command(db, command)?["view"].clone())
    }

    fn introduction(view: &Value) -> &Value {
        &view["opening"]["guide"]
    }

    fn answer_and_next(
        db: &mut Connection,
        issued: crate::study::Review,
        movement: &str,
    ) -> Result<Option<crate::study::Review>> {
        if matches!(issued.activity, crate::study::Activity::OpeningLine { .. }) {
            let view = serde_json::to_value(&issued)?;
            let action = if view["opening"]["role"] == "replay" {
                json!({"kind":"replay"})
            } else {
                json!({"kind":"play","movement":movement})
            };
            let accepted = opening_action(db, &view, action)?;
            match accepted["opening"]["phase"].as_str() {
                Some("accepted") => {
                    opening_action(db, &accepted, json!({"kind":"advance"}))?;
                }
                Some("complete") => {
                    opening_action(db, &accepted, json!({"kind":"leave"}))?;
                }
                _ => anyhow::bail!("Unexpected opening continuation {accepted}"),
            }
            return open_study(db);
        }
        review::answer(
            db,
            AnswerIntentV1 {
                attempt: issued.attempt,
                dataset: issued.dataset.clone(),
                action: AnswerAction::Play(movement.to_owned()),
            },
        )?;
        order::prepare_test(db, Utc::now().timestamp())?;
        review::next(
            db,
            Next {
                after: Some(issued.attempt),
                dataset: Some(issued.dataset),
            },
        )
    }

    #[tokio::test]
    async fn extra_cards_use_the_real_queue_and_settle_only_once() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("extra.sqlite3");
        let mut writer_db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let today = day_at(now)?;
        let dataset = db::dataset(&writer_db)?;
        for i in 0..93 {
            tactic(&writer_db, &format!("tactic-{i:03}"), None)?;
        }
        while !queue_store::seed_batch(&mut writer_db)? {}
        prepare_test_day(&mut writer_db, now)?;
        let active = open_study(&mut writer_db)?.unwrap();
        let writer = Writer::start(writer_db, None)?;
        let commands = |request: u8, quantity: u32| {
            serde_json::from_value::<add_new::Command>(json!({
                "request":format!("{request:032x}"),"day":today,"dataset":dataset,
                "kind":"tactic","quantity":quantity
            }))
        };

        // Two browser submissions queue before either is planned. Replaying the
        // first request recovers its receipt and cannot consume the second request.
        for (id, quantity) in [(1, 5), (2, 80)] {
            let input = commands(id, quantity)?;
            assert!(matches!(
                writer
                    .submit(false, move |db| add_new::submit(db, input, now))?
                    .wait()
                    .await?,
                add_new::Reply::Pending
            ));
        }
        let worker_path = path.clone();
        let worker = writer.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            assert!(turn(&worker_path, &worker, now, Lane::TacticAddNew, &mut None)?);
            assert!(turn(&worker_path, &worker, now, Lane::TacticAddNew, &mut None)?);
            Ok(())
        })
        .await??;

        for (id, quantity, expected) in [(1, 5, 5), (2, 80, 68)] {
            let input = commands(id, quantity)?;
            assert!(
                matches!(writer.submit(false, move |db| add_new::submit(db, input, now))?
                .wait().await?, add_new::Reply::Added { added } if added == expected)
            );
        }
        let conflict = commands(1, 6)?;
        assert!(matches!(
            writer
                .submit(false, move |db| add_new::submit(db, conflict, now))?
                .wait()
                .await?,
            add_new::Reply::Conflict
        ));

        let mut readback = Database::open(&path)?;
        assert_eq!(
            crate::study_store::current(&readback)?.unwrap().attempt,
            active.attempt
        );
        assert_eq!(counts(&readback, now)?.unwrap()["new"], 93);
        assert_eq!(
            readback.query_row("SELECT count(*) FROM learning", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        let mut card = active;
        for i in 0..93 {
            assert_eq!(
                crate::study_store::unanswered_card(&readback)?,
                Some(format!("tactic-{i:03}"))
            );
            let next = answer_and_next(&mut readback, card, "e2e4")?;
            if i == 92 {
                assert!(next.is_none());
                break;
            }
            card = next.unwrap();
        }
        assert_eq!(
            readback.query_row("SELECT count(*) FROM learning", [], |row| row
                .get::<_, i64>(0))?,
            93
        );
        open_day(&mut readback, &day_at(now + 86_400)?, now + 86_400)?;
        assert_eq!(
            day(&readback, &day_at(now + 86_400)?)?
                .unwrap()
                .tactic_limit,
            20
        );
        assert!(matches!(
            add_new::status(&readback, &format!("{:032x}", 1), &db::dataset(&readback)?)?,
            add_new::Reply::Added { added: 5 }
        ));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn focused_line_uses_ordinary_intake_and_preserves_competing_moves() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("focused.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let today = day_at(now)?;
        let dataset = db::dataset(&db)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
        let save = |db: &Connection, name: &str, moves: &[&str], repertoire: Option<&str>| {
            let input = serde_json::from_value(json!({
                "name":name,"color":"white","route":{"fen":"","moves":moves}
            }))?;
            crate::catalog::save_opening(db, &input, repertoire)
        };
        let book = save(
            &db,
            "Italian",
            &["e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "g8f6", "d2d3"],
            None,
        )?;
        let unrelated = save(&db, "London", &["d2d4", "d7d5", "c1f4"], None)?;
        db.execute(
            r#"INSERT INTO learning SELECT id,3,5,?1,?2 FROM cards
             WHERE answers IN ('["e2e4"]','["g1f3"]','["f1c4"]')"#,
            (now - 86400, now + 86400),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let line = save(
            &db,
            "Giuoco Piano",
            &[
                "e2e4", "e7e5", "g1f3", "b8c6", "f1c4", "f8c5", "c2c3", "g8f6", "d2d4",
            ],
            Some(&book),
        )?;
        let current = day(&db, &today)?.unwrap();
        let late: String = db.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('c2c3')",
            [],
            |r| r.get(0),
        )?;
        let reset: String = db.query_row(
            "SELECT id FROM active_cards WHERE repertoire_id=?1 AND answers=json_array('d2d4')",
            [&book],
            |r| r.get(0),
        )?;
        db.execute(
            "INSERT INTO learning VALUES(?1,3,5,?2,?3)",
            (&reset, now - 3600, now + 3600),
        )?;
        db::reset_review(&db, &reset)?;
        let mut proposed = current.clone();
        proposed.opening_limit = 10;
        assert!(
            !openings(&db, &proposed, &clock(&db)?)?
                .available
                .contains_key(&late)
        );
        let (goal_card, version): (String, i64) = db.query_row(
            "SELECT c.id,r.epoch FROM active_cards c JOIN current_opening_catalog_reply r ON r.card=c.id
             WHERE c.repertoire_id=?1 AND c.answers=json_array('d2d4')",
            [&unrelated], |r| Ok((r.get(0)?,r.get(1)?)),
        )?;
        let (goal, _) = crate::opening_priority::join(&db, &goal_card, version)?;
        let prefix = serde_json::to_string(&[crate::opening_priority::Proof {
            card: goal_card.clone(),
            parents: Vec::new(),
        }])?;
        crate::opening_priority::publish_prefix(
            &db,
            &crate::opening_priority::Basis::current(&db)?.unwrap(),
            &prefix,
            0,
            goal,
        )?;
        let original_projection = db.query_row(
            "SELECT prefix,processed_through,revision FROM opening_priority_projection",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )?;
        db.execute(
            "UPDATE openings SET canonical_route='{}' WHERE id IN (?1,?2)",
            (&book, &unrelated),
        )?;
        db.execute(
            "UPDATE daily_day SET mode='maia',order_profile=?1 WHERE day=?2",
            (daily_forecast::PROFILE, &today),
        )?;
        db.execute("UPDATE daily_clock SET last_order_day=?1", [&today])?;
        db.execute(
            "INSERT INTO daily_opening_order VALUES(?1,?2,-1)",
            (&today, &goal_card),
        )?;
        let request = "00000000000000000000000000000100";
        let start = || {
            serde_json::from_value(json!({
                "action":"start", "dataset":dataset,"request":request,"day":today,"expected":0,
                "repertoire":book,"line":line,"color":"white"
            }))
        };
        focus::apply(&mut db, start()?, now)?;
        focus::apply(&mut db, start()?, now)?;
        let read = Database::read(&path)?;
        read.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "daily_opening_order" | "opening_priority_projection",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let focused = openings(&read, &proposed, &clock(&read)?)?;
        assert!(focused.available.contains_key(&late));
        assert!(!focused.available.contains_key(&reset));
        assert!(read.query_row(
            "SELECT schedule_version>?2 FROM prepared_queue WHERE card_id=?1",
            (&reset, proposed.high_water),
            |r| r.get::<_, bool>(0),
        )?);

        drop(read);
        let persisted = serde_json::to_value(focus::current(&db, now)?.unwrap())?;
        assert_eq!(persisted["remaining_slots"], 0);
        assert_eq!(
            serde_json::to_value(focus::unseen(&db, now)?)?["unseen"],
            true
        );
        let writer = Writer::start(db, None)?;
        let mut pass = None;
        let guard = WorkerSqlGuard::default();
        guarded_worker_turn(&path, &writer, now, Lane::Openings, &mut pass, &guard).await?;
        guarded_worker_turn(&path, &writer, now, Lane::Order, &mut pass, &guard).await?;
        assert_worker_guard(&guard);
        writer
            .foreground(move |db| {
                assert!(open_study(db)?.is_none());
                assert_eq!(
                    db.query_row("SELECT count(*) FROM learning", [], |r| r.get::<_, i64>(0))?,
                    3
                );
                Ok(())
            })
            .await?;
        let addition_id = |index: u32| format!("{index:032x}");
        let additions = [1, 2, 3].map(|index| {
            json!({
                "dataset":dataset,"day":today,"request":addition_id(index),
                "kind":"opening","quantity":if index == 3 { 2 } else { 1 },"opening_focus":request
            })
        });
        writer
            .foreground(move |db| {
                for (index, addition) in additions.into_iter().enumerate() {
                    let reply = add_new::submit(db, serde_json::from_value(addition)?, now)?;
                    assert!(if index == 2 {
                        matches!(reply, add_new::Reply::Conflict)
                    } else {
                        matches!(reply, add_new::Reply::Pending)
                    });
                }
                Ok(())
            })
            .await?;
        for _ in 0..2 {
            tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::AddNew, &mut pass))?;
        }
        tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::Order, &mut pass))?;
        writer.foreground(move |db| {
            let granted = [1, 2].map(|index| add_new::status(db, &addition_id(index), &dataset));
            let added = granted.into_iter().map(|reply| match reply? {
                add_new::Reply::Added { added } => Ok(added),
                _ => anyhow::bail!("Missing focused addition receipt"),
            }).collect::<Result<Vec<_>>>()?;
            assert_eq!(added.iter().sum::<usize>(), 1);
            assert_eq!(day(db, &today)?.unwrap().opening_limit, 1);
            let offer = open_study(db)?.expect("one focused opening");
            let view = serde_json::to_value(&offer)?;
            assert_eq!(introduction(&view), "c2c3");
            let accepted = opening_action(db, &view, json!({"kind":"play","movement":"c2c3"}))?;
            assert_eq!(accepted["opening"]["feedback"]["rating"], "Good");
            assert_eq!(
                opening_action(db, &view, json!({"kind":"play","movement":"c2c3"}))?,
                accepted,
            );
            let moves = db.prepare(
                "SELECT answers FROM cards JOIN learning ON learning.card_id=cards.id ORDER BY answers",
            )?.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(moves, [r#"["c2c3"]"#, r#"["e2e4"]"#, r#"["f1c4"]"#, r#"["g1f3"]"#]);
            assert_eq!(charged(db, &day(db, &today)?.unwrap(), "opening")?, 1);
            focus::apply(db, serde_json::from_value(json!({
                "action":"stop","request":request,"dataset":dataset
            }))?, now)?;
            let actual = db.query_row(
                "SELECT prefix,processed_through,revision FROM opening_priority_projection", [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?,r.get::<_, i64>(2)?)),
            )?;
            assert_eq!(actual, original_projection);
            Ok(())
        }).await?;
        writer.close();
        Ok(())
    }

    #[test]
    fn focused_repertoire_preserves_its_saved_rank_when_unrelated_routes_are_unavailable()
    -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("repertoire-focus.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=1", [])?;
        let save = |name: &str, moves: &[&str], repertoire: Option<&str>| {
            catalog::save_opening(
                &db,
                &serde_json::from_value(json!({
                    "name":name,"color":"white","route":{"fen":"","moves":moves}
                }))?,
                repertoire,
            )
        };
        let book = save("First line", &["e2e4", "e7e5", "g1f3"], None)?;
        save("Second line", &["e2e4", "c7c5", "b1c3"], Some(&book))?;
        let outsider = save("Unrelated", &["d2d4"], None)?;
        db.execute(
            "INSERT INTO learning SELECT id,3,5,?1,?2 FROM cards WHERE answers=json_array('e2e4')",
            (now - 3600, now + 3600),
        )?;
        let (first, last): (String,String) = db.query_row(
            "SELECT min(id),max(id) FROM active_cards WHERE repertoire_id=?1 AND answers<>json_array('e2e4')",
            [&book], |r| Ok((r.get(0)?,r.get(1)?)),
        )?;
        let outsider_card: String = db.query_row(
            "SELECT id FROM active_cards WHERE repertoire_id=?1",
            [&outsider],
            |r| r.get(0),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        db.execute(
            "UPDATE openings SET canonical_route='{}' WHERE id=?1",
            [&outsider],
        )?;
        db.execute(
            "UPDATE daily_day SET mode='maia',order_profile=?1 WHERE day=?2",
            (daily_forecast::PROFILE, &key),
        )?;
        db.execute("UPDATE daily_clock SET last_order_day=?1", [&key])?;
        // The failed/out-of-scope ordinal must not even be decoded.
        db.execute(
            "INSERT INTO daily_opening_order VALUES(?1,?2,-1), (?1,?3,0), (?1,?4,1)",
            (&key, outsider_card, &last, &first),
        )?;
        let request = "f1000000000000000000000000000004";
        let dataset = db::dataset(&db)?;
        focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"start","dataset":dataset,"day":key,"request":request,
                "expected":0,"repertoire":book,"color":"white"
            }))?,
            now,
        )?;
        prepare_test_day(&mut db, now)?;
        assert_eq!(peek(&db, now)?.unwrap().0, last);
        db.execute(
            "UPDATE daily_opening_order SET ordinal=2 WHERE day=?1 AND card_id=?2",
            (&key, &last),
        )?;
        prepare_test_day(&mut db, now)?;
        assert_eq!(peek(&db, now)?.unwrap().0, first);
        let issued = open_study(&mut db)?.expect("ranked repertoire introduction");
        let movement: String = db.query_row(
            "SELECT json_extract(answers,'$[0]') FROM cards WHERE id=?1",
            [&first],
            |r| r.get(0),
        )?;
        assert_eq!(introduction(&serde_json::to_value(issued)?), &movement);
        Ok(())
    }

    #[test]
    fn focused_availability_uses_the_published_line_and_leaves_stop_available() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("availability.sqlite3"))?;
        let now = Utc::now().timestamp();
        let book = catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Original", "color":"white", "route":{"fen":"","moves":["e2e4"]}
            }))?,
            None,
        )?;
        catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Sibling", "color":"white", "route":{"fen":"","moves":["e2e4","e7e5","g1f3"]}
            }))?,
            Some(&book),
        )?;
        prepare_test_day(&mut db, now)?;
        let dataset = db::dataset(&db)?;
        let request = "f1000000000000000000000000000001";
        focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"start","dataset":dataset,"day":day_at(now)?,"request":request,
                "expected":0,"repertoire":book,"line":book,"color":"white"
            }))?,
            now,
        )?;
        assert_eq!(
            serde_json::to_value(focus::unseen(&db, now)?)?["unseen"],
            true
        );
        let canonical: String = db.query_row(
            "UPDATE openings SET canonical_route=NULL WHERE id=?1 RETURNING route",
            [&book],
            |row| row.get(0),
        )?;
        let before = db.total_changes();
        assert!(matches!(focus::unseen(&db, now), Err(error) if error.is::<Preparing>()));
        assert!(focus::current(&db, now)?.is_some());
        let replay = focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"start","dataset":dataset,"day":day_at(now)?,"request":request,
                "expected":0,"repertoire":book,"line":book,"color":"white"
            }))?,
            now,
        )?;
        assert_eq!(
            serde_json::to_value(replay)?,
            json!({"request":request,"active":true})
        );
        let focus_revision = serde_json::to_value(focus::status(&db, now)?)?["revision"].clone();
        let rejected = focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"start","dataset":dataset,"day":day_at(now)?,
                "request":"f1000000000000000000000000000007","expected":focus_revision,
                "repertoire":book,"line":book,"color":"white"
            }))?,
            now,
        );
        assert!(matches!(rejected, Err(error) if error.is::<catalog::RouteUnavailable>()));
        assert_eq!(db.total_changes(), before);
        // The existing focus may end even while its route is unavailable.
        focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"stop","dataset":dataset,"request":request
            }))?,
            now,
        )?;
        assert!(focus::current(&db, now)?.is_none());
        db.execute(
            "UPDATE openings SET canonical_route=?2 WHERE id=?1",
            (&book, canonical),
        )?;
        let request = "f1000000000000000000000000000008";
        let focus_revision = serde_json::to_value(focus::status(&db, now)?)?["revision"].clone();
        focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"start","dataset":dataset,"day":day_at(now)?,"request":request,
                "expected":focus_revision,"repertoire":book,"line":book,"color":"white"
            }))?,
            now,
        )?;
        db.execute("UPDATE openings SET archived=1 WHERE id=?1", [&book])?;
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM opening_reply_line link JOIN active_opening_position c
             ON c.id=link.card WHERE link.line=?1 AND NOT EXISTS(SELECT 1 FROM learning WHERE card_id=c.id))",
            [&book], |r| r.get::<_, bool>(0),
        )?);
        assert_eq!(
            serde_json::to_value(focus::unseen(&db, now)?)?["unseen"],
            false
        );
        assert!(focus::current(&db, now)?.is_some());
        focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"stop","dataset":dataset,"request":request
            }))?,
            now,
        )?;
        assert!(focus::current(&db, now)?.is_none());
        Ok(())
    }

    #[test]
    fn focused_availability_and_issuance_include_a_later_authored_occurrence() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("repeated-focus.sqlite3"))?;
        let now = Utc::now().timestamp();
        let line = catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Knight return","color":"white","start_at":4,
                "route":{"fen":"","moves":["g1f3","g8f6","f3g1","f6g8","g1f3"]}
            }))?,
            None,
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let dataset = db::dataset(&db)?;
        let request = "f1000000000000000000000000000010";
        let started = focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"start","dataset":dataset,"day":day_at(now)?,"request":request,
                "expected":0,"repertoire":line,"line":line,"color":"white"
            }))?,
            now,
        )?;
        assert_eq!(serde_json::to_value(started)?["active"], true);
        assert_eq!(
            serde_json::to_value(focus::unseen(&db, now)?)?["unseen"],
            true
        );
        prepare_test_day(&mut db, now)?;
        let issued = open_study(&mut db)?.expect("introduction at the authored occurrence");
        let view = serde_json::to_value(issued)?;
        assert_eq!(view["opening"]["index"], 2);
        assert_eq!(introduction(&view), "g1f3");
        Ok(())
    }

    #[test]
    fn focused_availability_bounds_the_exact_lead_in_witness() -> Result<()> {
        use pgn_reader::shakmaty::Position;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("focus-prefix-bound.sqlite3"))?;
        let now = Utc::now().timestamp();
        let save = |db: &Connection, moves: Vec<String>, start_at, repertoire| {
            catalog::save_opening(
                db,
                &catalog::OpeningInput {
                    name: "Exact lead-in".into(),
                    color: "white".into(),
                    route: chess::Route {
                        fen: String::new(),
                        moves,
                    },
                    start_at,
                },
                repertoire,
            )
        };
        let book = save(&db, vec!["e2e4".into()], 0, None)?;
        let focused = save(
            &db,
            vec!["e2e4".into(), "e7e5".into(), "g1f3".into()],
            2,
            Some(&book),
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,?1,?2 FROM active_opening_position
             WHERE repertoire_id=?3 AND answers=json_array('g1f3')",
            (now, now + 86_400, &book),
        )?;
        prepare_test_day(&mut db, now)?;
        let dataset = db::dataset(&db)?;
        let request = "f1000000000000000000000000000009";
        focus::apply(
            &mut db,
            focus::Command::Start {
                dataset: dataset.clone(),
                request: request.into(),
                day: day_at(now)?,
                expected: 0,
                scope: focus::Scope {
                    repertoire: book.clone(),
                    color: "white".into(),
                    line: Some(focused),
                },
            },
            now,
        )?;
        let unseen = || -> Result<Value> {
            Ok(serde_json::to_value(focus::unseen(&db, now)?)?["unseen"].clone())
        };
        assert_eq!(unseen()?, true);
        crate::opening_catalog::archive_line(&db, &book)?;
        assert_eq!(unseen()?, false);

        // Vary only opponent moves. All these real published lines share
        // the lead-in, and each authors its learner move only after it.
        let mut board = chess::position("")?;
        let opening_move = chess::parse_move(&board, "e2e4")?;
        board.play_unchecked(opening_move);
        let mut alternatives = Vec::new();
        for opponent in board.legal_moves() {
            let mut continuation = board.clone();
            continuation.play_unchecked(opponent);
            let learner = chess::parse_move(&continuation, "g1f3")?;
            continuation.play_unchecked(learner);
            for reply in continuation.legal_moves() {
                alternatives.push(vec![
                    "e2e4".into(),
                    chess::uci(opponent),
                    "g1f3".into(),
                    chess::uci(reply),
                ]);
            }
        }
        let steps = Arc::new(AtomicUsize::new(0));
        let meter = steps.clone();
        db.progress_handler(
            1,
            Some(move || {
                meter.fetch_add(1, Relaxed);
                false
            }),
        );
        let mut measured = Vec::new();
        for (index, moves) in alternatives.into_iter().take(249).enumerate() {
            save(&db, moves, 2, Some(&book))?;
            match index + 2 {
                128 => assert_eq!(unseen()?, false),
                129 | 250 => {
                    steps.store(0, Relaxed);
                    assert!(
                        matches!(unseen(), Err(error) if error.is::<catalog::RouteUnavailable>())
                    );
                    measured.push(steps.load(Relaxed));
                }
                _ => (),
            }
        }
        assert_eq!(measured.len(), 2);
        assert!(
            measured[1] <= measured[0] + 128,
            "Focus prefix overflow SQL work grew from {} to {} VM steps",
            measured[0],
            measured[1]
        );

        // This published route starts at e4 and sorts after the context-only
        // routes at that prefix. Availability keeps its one-page budget.
        save(&db, vec!["e2e4".into(), "h7h6".into()], 0, Some(&book))?;
        assert!(matches!(unseen(), Err(error) if error.is::<catalog::RouteUnavailable>()));
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "opening_catalog_line",
                column_name: "drill_root" | "drill_path",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let issued = review::next_at(&mut db, Next { after: None, dataset: Some(dataset.clone()) }, now)?
            .expect("Focus should issue the newly authored lead-in from the prepared order");
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let view = serde_json::to_value(issued)?;
        assert_eq!(view["opening"]["index"], 0);
        assert_eq!(introduction(&view), "e2e4");
        assert_eq!(
            serde_json::to_value(focus::current(&db, now)?)?["request"],
            request
        );
        let stopped = focus::apply(
            &mut db,
            focus::Command::Stop {
                dataset,
                request: request.into(),
            },
            now,
        )?;
        assert_eq!(
            serde_json::to_value(stopped)?,
            json!({"request":request,"active":false})
        );
        assert!(focus::current(&db, now)?.is_none());
        Ok(())
    }

    #[test]
    fn delayed_focused_stop_preserves_todays_grouped_continuation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("rollover.sqlite3"))?;
        let yesterday = Utc::now().timestamp() - 86_400;
        let now = yesterday + 86_400;
        let dataset = db::dataset(&db)?;
        let book = catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Grouped", "color":"white", "route":{"fen":"","moves":["d2d4","d7d5","c2c4"]}
            }))?,
            None,
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, yesterday)?;
        let request = "f1000000000000000000000000000002";
        focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"start","dataset":dataset,"day":day_at(yesterday)?,"request":request,
                "expected":0,"repertoire":book,"line":book,"color":"white"
            }))?,
            yesterday,
        )?;

        db.execute(
            "INSERT INTO learning SELECT id,3,5,?1,?2+(answers=json_array('c2c4'))
             FROM active_cards WHERE kind='opening'",
            (yesterday - 120, yesterday - 60),
        )?;
        prepare_test_day(&mut db, now)?;
        assert!(focus::current(&db, now)?.is_none());
        let selected = queue_store::select(&db, now)?.expect("ordinary opening after rollover");
        assert_eq!(selected.opening_pass.as_ref().unwrap().targets.len(), 2);
        let before: (String, i64, i64) = db.query_row(
            "SELECT plan,cursor,openings FROM queue_opening_pass CROSS JOIN daily_clock",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"stop","dataset":dataset,"request":request
            }))?,
            now,
        )?;
        let after = db.query_row(
            "SELECT plan,cursor,openings FROM queue_opening_pass CROSS JOIN daily_clock",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(before, after);
        let child = &selected.opening_pass.as_ref().unwrap().targets[1].1;
        let cursor = |db: &Connection| -> Result<(i64, i64, bool)> {
            Ok(db.query_row("SELECT head,cursor,basis=revision FROM study_order_state", [], |r|
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            )?)
        };
        let (head, first, ready) = cursor(&db)?;
        assert!(ready);
        queue_store::finish(&db, selected.work, true, now)?;
        assert!(queue_store::advance_opening_pass(&db, child, now)?.is_some());
        assert_eq!(cursor(&db)?, (head, first + 1, true));
        Ok(())
    }

    #[test]
    fn focused_pending_recovers_own_interruption_and_leaves_ordinary_again_queued() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("pending.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let day = day_at(now)?;
        let dataset = db::dataset(&db)?;
        let book = catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Grouped", "color":"white", "route":{"fen":"","moves":["d2d4","d7d5","c2c4"]}
            }))?,
            None,
        )?;
        let root_card: String = db.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('d2d4')",
            [],
            |r| r.get(0),
        )?;
        db.execute(
            "INSERT INTO learning VALUES(?1,3,5,?2,?3)",
            (&root_card, now - 3600, now + 3600),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        queue_store::admit_repeat(&db, &root_card, 42, now)?;
        let ordinary = |db: &Connection| -> Result<(i64, i64, Option<String>)> {
            Ok(db.query_row("SELECT obligation,available_after,opening_focus FROM queue_pending WHERE card_id=?1",
                [&root_card], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?)
        };
        let retained = ordinary(&db)?;
        assert_eq!(retained.2, None);
        let request = "f1000000000000000000000000000003";
        focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"start","dataset":dataset,"day":day,"request":request,
                "expected":0,"repertoire":book,"line":book,"color":"white"
            }))?,
            now,
        )?;
        prepare_test_day(&mut db, now)?;
        let selected = queue_store::select(&db, now)?.expect("focused child");
        assert_ne!(selected.card, root_card);
        assert_eq!(selected.opening_pass.unwrap().targets.len(), 1);
        queue_store::finish(&db, selected.work, false, now)?;
        let pending = db.query_row(
            "SELECT opening_focus FROM queue_pending WHERE card_id=?1",
            [&selected.card],
            |r| r.get::<_, String>(0),
        )?;
        assert_eq!(pending, request);
        assert_eq!(ordinary(&db)?, retained);
        drop(db);
        let mut db = Database::open(&path)?;
        prepare_test_day(&mut db, now)?;
        let resumed = open_study(&mut db)?.expect("focused child after restart");
        let resumed = serde_json::to_value(&resumed)?;
        assert_eq!(introduction(&resumed), "c2c4");
        let action = json!({"kind":"reveal"});
        let missed = opening_action(&mut db, &resumed, action.clone())?;
        assert_eq!(missed["opening"]["feedback"]["rating"], "Again");
        let after_again = db.total_changes();
        assert_eq!(opening_action(&mut db, &resumed, action)?, missed);
        assert_eq!(db.total_changes(), after_again);
        let focused_again = db.query_row(
            "SELECT line,assessment FROM opening_route_miss WHERE card=?1",
            [&selected.card],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )?;
        assert_eq!(focused_again.0, book);
        assert_eq!(focused_again.1, missed["opening"]["assessment"].as_i64().unwrap());
        let corrected = opening_action(&mut db, &missed, json!({"kind":"play","movement":"c2c4"}))?;
        assert_eq!(corrected["opening"]["phase"], "complete");
        opening_action(&mut db, &corrected, json!({"kind":"leave"}))?;
        prepare_test_day(&mut db, now)?;
        assert!(open_study(&mut db)?.is_none(), "an exhausted focus cannot shorten the wait");
        assert_eq!(ordinary(&db)?, retained);
        assert_eq!(
            db.query_row("SELECT count(*) FROM attempts WHERE result IS NOT NULL", [], |r| r.get::<_,i64>(0))?,
            1
        );
        focus::apply(
            &mut db,
            serde_json::from_value(json!({
                "action":"stop","dataset":dataset,"request":request
            }))?,
            now,
        )?;
        db.execute("UPDATE queue_state SET selected=?1", [retained.1])?;
        prepare_test_day(&mut db, now)?;
        // The first pass parks the blocked ordinary witness. Recapture the
        // prepared order against that marker before asserting exhaustion.
        order::prepare_test(&mut db, now)?;
        assert!(queue_store::select(&db, now)?.is_none(),
            "the ordinary retry cannot bypass the same interrupted authored route");
        assert_eq!(ordinary(&db)?, retained);
        Ok(())
    }

    #[tokio::test]
    async fn extra_openings_follow_prerequisites_and_discard_the_unfilled_quantity() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("extra-opening.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let today = day_at(now)?;
        let dataset = db::dataset(&db)?;
        db.execute(
            "UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0",
            [],
        )?;
        opening(
            &db,
            "Three moves",
            &["d2d4", "d7d5", "c2c4", "e7e6", "b1c3"],
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        // A marker added after an ordinary day opens cannot hold intake.
        db.execute("UPDATE daily_clock SET cutover_day=?1", [&today])?;
        let writer = Writer::start(db, None)?;
        let input = serde_json::from_value::<add_new::Command>(json!({
            "request":"aabbccddeeff0123aabbccddeeff0123","day":today,"dataset":dataset,
            "kind":"opening","quantity":5
        }))?;
        writer
            .submit(false, move |db| add_new::submit(db, input, now))?
            .wait()
            .await?;
        let worker_path = path.clone();
        let worker = writer.clone();
        tokio::task::spawn_blocking(move || {
            turn(&worker_path, &worker, now, Lane::AddNew, &mut None)
        })
        .await??;
        let mut db = Database::open(&path)?;
        assert!(matches!(
            add_new::status(&db, "aabbccddeeff0123aabbccddeeff0123", &db::dataset(&db)?)?,
            add_new::Reply::Added { added: 3 }
        ));
        assert_eq!(day(&db, &today)?.unwrap().opening_limit, 3);
        let mut next = open_study(&mut db)?;
        for movement in ["d2d4", "c2c4", "b1c3"] {
            let card = next.unwrap();
            assert_eq!(introduction(&serde_json::to_value(&card)?), movement);
            next = answer_and_next(&mut db, card, movement)?;
        }
        assert!(next.is_none());
        Ok(())
    }

    #[test]
    fn an_open_day_keeps_its_intake_decision_across_marker_changes_and_rollover() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("intake.sqlite3"))?;
        let now = Utc::now().timestamp();
        let today = day_at(now)?;
        let tomorrow = day_at(now + 86_400 + 3_600)?;
        db.execute("UPDATE daily_clock SET cutover_day=?1", [&today])?;
        open_day(&mut db, &today, now)?;
        db.execute("UPDATE daily_clock SET cutover_day=NULL", [])?;
        open_day(&mut db, &today, now)?;
        let held = day(&db, &today)?.unwrap();
        assert!(held.intake_held);
        assert_eq!((held.opening_limit, held.tactic_limit), (0, 0));
        open_day(&mut db, &tomorrow, now + 86_400 + 3_600)?;
        let regular = day(&db, &tomorrow)?.unwrap();
        assert!(!regular.intake_held);
        assert_eq!((regular.opening_limit, regular.tactic_limit), (20, 20));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guarded_add_new_publishes_one_slot_for_the_addressed_focus() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("guarded-focus-addition.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let today = day_at(now)?;
        let dataset = db::dataset(&db)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
        opening(&db, "Early unrelated line", &["d2d4"])?;
        let repertoire = catalog::save_opening(
            &db,
            &serde_json::from_value(json!({
                "name":"Exact focus","color":"white","route":{"fen":"","moves":["e2e4","e7e5","g1f3"]}
            }))?,
            None,
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        let focus_request = "ab000000000000000000000000000010";
        let addition_request = "ab000000000000000000000000000011";
        focus::apply(&mut db, serde_json::from_value(json!({
            "action":"start", "dataset":dataset, "day":today, "request":focus_request,
            "expected":0, "repertoire":repertoire, "line":repertoire, "color":"white"
        }))?, now)?;
        prepare_test_day(&mut db, now)?;
        assert!(matches!(add_new::submit(&mut db, serde_json::from_value(json!({
            "dataset":dataset, "day":today, "request":addition_request, "kind":"opening",
            "quantity":1, "opening_focus":focus_request
        }))?, now)?, add_new::Reply::Pending));
        let writer = Writer::start(db, None)?;
        let guard = WorkerSqlGuard::default();
        assert!(guarded_worker_turn(&path, &writer, now, Lane::AddNew, &mut None, &guard).await?);
        assert_worker_guard(&guard);

        let mut readback = Database::open(&path)?;
        let day = day(&readback, &today)?.context("Missing focused Study day")?;
        assert_eq!(day.opening_limit, 1);
        assert_eq!(lane_size(&readback, &day, "opening")?, (1, 1));
        assert!(matches!(add_new::status(&readback, addition_request, &dataset)?, add_new::Reply::Added { added: 1 }));
        let issued = open_study(&mut readback)?.context("The added slot must offer the addressed focus")?;
        assert_eq!(introduction(&serde_json::to_value(issued)?), "e2e4");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn extra_opening_priority_saves_completion_evidence_before_next() -> Result<()> {
        use crate::opening_priority::{self, Basis};
        let root = tempfile::tempdir()?;
        let path = root.path().join("extra-priority.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let today = day_at(now)?;
        let dataset = db::dataset(&db)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0", [])?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        opening(
            &db,
            "After cutoff",
            &["d2d4", "d7d5", "c2c4", "e7e6", "b1c3"],
        )?;
        let (target, version): (String, i64) = db.query_row(
            "SELECT id,epoch FROM cards JOIN current_opening_catalog_reply ON card=id
             WHERE answers='[\"b1c3\"]'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (goal, _) = opening_priority::join(&db, &target, version)?;
        db.execute_batch(
            "CREATE TRIGGER test_priority_reads_private_study AFTER UPDATE ON opening_priority
             BEGIN SELECT work FROM study_work WHERE attempt=1; END;",
        )?;
        let writer = Writer::start(db, None)?;
        let input = serde_json::from_value::<add_new::Command>(json!({
            "request":"0123456789abcdef0123456789abcdef","day":today,"dataset":dataset,
            "kind":"opening","quantity":5
        }))?;
        writer
            .submit(false, move |db| add_new::submit(db, input, now))?
            .wait()
            .await?;
        let refusal = WorkerSqlGuard::default();
        let denied = guarded_worker_turn(&path, &writer, now, Lane::AddNew, &mut None, &refusal)
            .await
            .expect_err("priority goal publication must reject private Study access");
        assert!(
            refusal.0.lock().unwrap().denied.iter().any(|event|
                event.contains("study_work") && event.contains("test_priority_reads_private_study")),
            "expected denial in the real priority goal update: {denied:#}",
        );
        let probe = Database::read(&path)?;
        assert!(matches!(
            add_new::status(&probe, "0123456789abcdef0123456789abcdef", &dataset)?,
            add_new::Reply::Pending
        ));
        assert_eq!(day(&probe, &today)?.unwrap().opening_limit, 0);
        assert!(opening_priority::published_prefix(&probe, &Basis::current(&probe)?.unwrap())?.is_none());
        drop(probe);
        writer.foreground(|db| {
            db.execute_batch("DROP TRIGGER test_priority_reads_private_study;")?;
            Ok(())
        }).await?;

        let guard = WorkerSqlGuard::default();
        assert!(guarded_worker_turn(&path, &writer, now, Lane::AddNew, &mut None, &guard).await?);
        assert_worker_guard(&guard);

        let mut db = Database::open(&path)?;
        let basis = Basis::current(&db)?.unwrap();
        let prefix = opening_priority::published_prefix(&db, &basis)?.unwrap();
        assert_eq!(prefix.len(), 3);
        assert_eq!(prefix[2].card, target);
        assert!(matches!(
            add_new::status(&db, "0123456789abcdef0123456789abcdef", &db::dataset(&db)?)?,
            add_new::Reply::Added { added: 3 }
        ));
        let current = day(&db, &today)?.unwrap();
        let basis_clock = clock(&db)?;
        prepare_test_due(&mut db, &current, &basis_clock)?;
        let mut next = open_study(&mut db)?;
        for movement in ["d2d4", "c2c4", "b1c3"] {
            let card = next.unwrap();
            assert_eq!(introduction(&serde_json::to_value(&card)?), movement);
            next = answer_and_next(&mut db, card, movement)?;
        }
        assert!(next.is_none());
        // Edit before the ordinary priority worker has had its first turn.
        opening(&db, "Unrelated new route", &["h2h3"])?;
        let proof = opening_priority::roots(&db, goal - 1)?.pop().unwrap();
        assert!(proof.witnessed);
        Ok(())
    }

    #[test]
    fn study_next_spreads_introductions_and_restarts_with_the_same_sequence() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("mix.sqlite3"))?;
        let now = Utc::now().timestamp();
        for i in 0..170 {
            let due = (i < 150).then_some(now - 1);
            tactic(&db, &format!("tactic-{i:03}"), due)?;
            let name = format!("Opening {i:03}");
            opening(&db, &name, &["e2e4"])?;
            if let Some(due) = due {
                db.execute(
                    "INSERT INTO learning SELECT id,1.0,1.0,?2,?2 FROM cards WHERE title=?1",
                    (&name, due),
                )?;
            }
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let key = day_at(now)?;
        let mut lanes = HashMap::new();
        for (intro, sql) in [
            (
                false,
                "SELECT card_id,kind FROM daily_due WHERE day=?1 AND generation=(SELECT due_head FROM daily_day WHERE day=?1) ORDER BY ordinal",
            ),
            (
                true,
                "SELECT card_id,kind FROM daily_new WHERE day=?1 AND committed=0 AND waiting=0 ORDER BY ordinal,card_id",
            ),
        ] {
            for row in db.prepare(sql)?.query_map([&key], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })? {
                let (card, kind) = row?;
                lanes
                    .entry((intro, kind))
                    .or_insert_with(std::collections::VecDeque::new)
                    .push_back(card);
            }
        }
        assert_eq!(lanes[&(true, "opening".to_owned())].len(), 20);
        assert_eq!(lanes[&(true, "tactic".to_owned())].len(), 20);
        let mut issued = open_study(&mut db)?.unwrap();
        let mut sequence = Vec::new();
        let mut positions = Vec::new();
        let mut last_kind = None;
        const RESTART_AFTER: usize = 169;
        let reopened = root.path().join("restart.sqlite3");
        for i in 0..340 {
            let card = crate::study_store::unanswered_card(&db)?.unwrap();
            let intro = db::prior_review(&db, &card)?.is_none();
            let kind = issued.kind.clone();
            if intro {
                positions.push(i);
            }
            if let Some(last) = &last_kind
                && lanes
                    .get(&(intro, kind.clone()))
                    .is_some_and(|lane| !lane.is_empty())
                && lanes.iter().any(|((is_intro, other), lane)| {
                    *is_intro == intro && *other != kind && !lane.is_empty()
                })
            {
                assert_ne!(
                    last, &kind,
                    "alternate when both kinds in the chosen group are ready"
                );
            }
            assert_eq!(
                lanes.get_mut(&(intro, kind.clone())).unwrap().pop_front(),
                Some(card.clone())
            );
            last_kind = Some(kind);
            sequence.push((issued.attempt, card));
            if i == RESTART_AFTER {
                db.backup(rusqlite::DatabaseName::Main, &reopened, None)?;
                let fresh_connection = Database::init(&reopened)?;
                fresh_connection.execute("UPDATE cards SET title='Renamed for restart'", [])?;
            }
            let next = answer_and_next(&mut db, issued, "e2e4")?;
            if i == 339 {
                assert!(next.is_none());
                break;
            }
            issued = next.unwrap();
        }
        assert!(lanes.values().all(|lane| lane.is_empty()));
        assert!(positions[0] < 20);
        for range in [0..113, 113..226, 226..340] {
            assert!(positions.iter().filter(|&&i| range.contains(&i)).count() >= 10);
        }
        let gaps: HashSet<_> = positions
            .windows(2)
            .map(|pair| pair[1] - pair[0] - 1)
            .collect();
        assert!(gaps.len() > 1 && gaps.iter().all(|gap| (1..=12).contains(gap)));
        assert_eq!(charged(&db, &day(&db, &key)?.unwrap(), "opening")?, 20);
        assert_eq!(charged(&db, &day(&db, &key)?.unwrap(), "tactic")?, 20);
        assert_eq!(
            db.query_row("SELECT count(*) FROM daily_due_size", [], |r| r
                .get::<_, i64>(0))?,
            0
        );

        let mut restarted = Database::init(&reopened)?;
        let mut next = open_study(&mut restarted)?;
        for (attempt, card) in &sequence[RESTART_AFTER..] {
            let resumed = next.unwrap();
            assert_eq!(resumed.attempt, *attempt);
            assert_eq!(
                crate::study_store::unanswered_card(&restarted)?.as_ref(),
                Some(card)
            );
            next = answer_and_next(&mut restarted, resumed, "e2e4")?;
        }
        assert!(next.is_none());
        Ok(())
    }

    #[test]
    fn study_counts_follow_accepted_grades_during_order_rebuild() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("study-summary.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        tactic(&db, "new-tactic", None)?;
        tactic(&db, "due-tactic", Some(now - 60))?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let read = |db: &mut Connection| review::counts(db)?.context("Today's Study counts");
        let dataset = crate::db::dataset(&db)?;
        let next = |after| Next { after, dataset: Some(dataset.clone()) };
        let snapshot = read(&mut db)?;
        assert_eq!(snapshot["new"], 1);
        assert_eq!(snapshot["reviews"], 1);
        let mut after = None;
        for _ in 0..2 {
            let issued = review::next_at(&mut db, next(after), now)?.context("Daily work")?;
            let card = crate::study_store::test_attempt_card(&db, issued.attempt)?;
            let input = || AnswerIntentV1 {
                attempt: issued.attempt,
                dataset: issued.dataset.clone(),
                action: if card == "due-tactic" {
                    AnswerAction::Reveal
                } else {
                    AnswerAction::Play("e2e4".to_owned())
                },
            };
            if card == "new-tactic" {
                // Membership and the plan can become unavailable after Next.
                db.execute("UPDATE daily_day SET tactics_version=NULL WHERE day=?1", [&key])?;
                assert_eq!(read(&mut db)?["new"], json!({"at_least":1}));
            }
            let accepted = serde_json::to_value(review::answer(&mut db, input())?)?;
            let totals = read(&mut db)?;
            let writes = db.total_changes();
            assert_eq!(serde_json::to_value(review::answer(&mut db, input())?)?, accepted);
            assert_eq!(read(&mut db)?, totals);
            assert_eq!(db.total_changes(), writes);
            assert_eq!(totals["reviews"], 1, "Again keeps its committed repeat");
            if card == "new-tactic" {
                assert_eq!(totals["new"], json!({"at_least":0}));
            }
            review::complete_test_correction(&mut db, &issued.dataset, issued.attempt)?;
            after = Some(issued.attempt);
            prepare_test_day(&mut db, now)?;
        }
        assert!(crate::db::prior_review(&db, "new-tactic")?.is_some());
        let totals = read(&mut db)?;
        assert_eq!(totals["new"], 0);
        assert_eq!(totals["reviews"], 1);
        let repeat = review::next_at(&mut db, next(after), now)?.context("Committed repeat")?;
        assert_eq!(crate::study_store::test_attempt_card(&db, repeat.attempt)?, "due-tactic");
        review::answer(&mut db, AnswerIntentV1 {
            attempt: repeat.attempt,
            dataset: repeat.dataset,
            action: AnswerAction::Play("e2e4".to_owned()),
        })?;
        assert_eq!(read(&mut db)?["reviews"], 0);
        db.execute("UPDATE daily_day SET due_head=NULL WHERE day=?1", [&key])?;
        assert_eq!(read(&mut db)?["reviews"], json!({"at_least":0}));
        Ok(())
    }

    #[test]
    fn saturated_pending_counts_report_lower_bounds_without_scanning_the_suffix() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("pending-count-prefix.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let fen = chess::fen(&chess::position("")?);
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10001)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             SELECT printf('a-captured-%05d',i),'tactic',CAST(x'ff' AS TEXT),'white',?1,
                    printf('a-captured-%05d',i),'[\"e2e4\"]',1 FROM n",
            [&fen],
        )?;
        crate::games::test_puzzle_game(&db, "pending-game", Some(&key))?;
        let add_games = |db: &Connection, first: i64, last: i64| -> Result<()> {
            db.execute(
                "WITH RECURSIVE n(i) AS (VALUES(?1) UNION ALL SELECT i+1 FROM n WHERE i<?2)
                 INSERT INTO cards(id,kind,title,color,fen,position_id,answers,source_game_id,source_ply)
                 SELECT printf('z-game-%05d',i),'tactic',CAST(x'ff' AS TEXT),'white',?3,
                        printf('z-game-%05d',i),'[\"e2e4\"]','pending-game',i FROM n",
                (first, last, &fen),
            )?;
            db.execute(
                "INSERT INTO game_puzzle_day(card,played_day)
                 SELECT id,?1 FROM cards WHERE source_game_id='pending-game'
                   AND source_ply BETWEEN ?2 AND ?3",
                (&key, first, last),
            )?;
            Ok(())
        };
        add_games(&db, 1, 1)?;
        while !queue_store::seed_batch(&mut db)? {}
        let reserve = |db: &Connection| -> Result<()> {
            db.execute(
                "INSERT OR IGNORE INTO queue_pending(card_id,kind,availability,available_after,accepted_at)
                 SELECT card_id,kind,availability_version,0,0 FROM prepared_queue",
                [],
            )?;
            Ok(())
        };
        reserve(&db)?;
        prepare_test_day(&mut db, now)?;

        let measure = |db: &Connection| -> Result<(Value, usize)> {
            db.flush_prepared_statement_cache();
            let steps = Arc::new(AtomicUsize::new(0));
            let measured = steps.clone();
            let writes = db.total_changes();
            db.progress_handler(1, Some(move || {
                measured.fetch_add(1, Relaxed);
                false
            }));
            let result = counts(db, now);
            db.progress_handler(0, None::<fn() -> bool>);
            assert_eq!(db.total_changes(), writes, "count reads must remain read-only");
            Ok((result?.unwrap(), steps.load(Relaxed)))
        };
        let (before, before_steps) = measure(&db)?;
        assert_eq!(before["captured"], json!({"at_least":10_000}));
        assert_eq!(before["games"], json!({"at_least":0}));
        assert_eq!(before["new"], json!({"at_least":0}));
        assert_eq!(before["reviews"], json!({"at_least":0}));
        assert_eq!(before["immediate"], json!({"at_least":10_000}));
        assert_eq!(before["preparing"], true);

        // The hidden source grows behind the same bounded prefix. Invalid
        // display text and the extra accepted work must not expand this read.
        add_games(&db, 2, 1001)?;
        reserve(&db)?;
        order::prepare_test(&mut db, now)?;
        let (after, after_steps) = measure(&db)?;
        assert_eq!(after, before);
        assert!(after_steps <= before_steps + 1000,
            "pending suffix expanded count work from {before_steps} to {after_steps} VM steps");

        // Once the pending cohort fits, exact source counts are available
        // again; captures remain capped independently in the unreserved lane.
        db.execute(
            "DELETE FROM queue_pending WHERE card_id IN (
               SELECT card_id FROM prepared_queue WHERE tactic_source='captured')",
            [],
        )?;
        order::prepare_test(&mut db, now)?;
        let complete = counts(&db, now)?.unwrap();
        assert_eq!(complete["games"], 1001);
        assert_eq!(complete["captured"], json!({"at_least":10_000}));
        assert_eq!(complete["new"], 0);
        assert_eq!(complete["reviews"], 0);
        assert_eq!(complete["preparing"], false);
        Ok(())
    }

    #[test]
    fn regular_daily_work_precedes_large_captured_and_game_backlogs() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("regular-before-backlogs.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        db.execute(
            "UPDATE new_opening_settings SET opening_limit=1,tactic_limit=3",
            [],
        )?;
        opening(&db, "Daily opening", &["e2e4"])?;
        for index in 0..73 {
            tactic(&db, &format!("regular-{index:03}"), (index < 70).then_some(now - 1))?;
        }
        let fen = chess::fen(&chess::position("")?);
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<70)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             SELECT printf('captured-%04d',i),'tactic','Captured','white',?1,
                    printf('captured-%04d',i),'[\"e2e4\"]',1 FROM n",
            [&fen],
        )?;
        crate::games::test_puzzle_game(&db, "backfilled-game", Some(&key))?;
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers,source_game_id,source_ply)
             SELECT printf('game-%04d',i),'tactic','Game','white',?1,
                    printf('game-%04d',i),'[\"e2e4\"]','backfilled-game',i FROM n",
            [&fen],
        )?;
        db.execute(
            "INSERT INTO game_puzzle_day(card,played_day)
             SELECT id,?1 FROM cards WHERE source_game_id='backfilled-game'",
            [&key],
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let mut regular: HashSet<String> = db.prepare(
            "SELECT card_id FROM daily_due WHERE day=?1
               AND generation=(SELECT due_head FROM daily_day WHERE day=?1)
             UNION SELECT n.card_id FROM daily_new n JOIN daily_day d ON d.day=n.day
               WHERE n.day=?1 AND n.committed=0
                 AND n.generation=CASE n.kind WHEN 'opening' THEN d.opening_new_head ELSE d.tactic_new_head END",
        )?.query_map([&key], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
        assert_eq!(regular.len(), 74);
        let initial = counts(&db, now)?.unwrap();
        assert_eq!(initial["new"], 4);
        assert_eq!(initial["reviews"], 70);
        assert_eq!(initial["immediate"], 1070);
        assert_eq!(initial["captured"], 70);
        assert_eq!(initial["games"], 1000);

        let mut next = open_study(&mut db)?;
        for index in 0..74 {
            let mut issued = next.take().expect("ordinary work must precede both backlogs");
            if index == 64 {
                let attempt = issued.attempt;
                drop(db);
                db = Database::init(&path)?;
                issued = open_study(&mut db)?.expect("retain the active ordinary target on reopen");
                assert_eq!(issued.attempt, attempt);
            }
            let card = crate::study_store::unanswered_card(&db)?.unwrap();
            assert!(regular.remove(&card), "non-daily or duplicate target before daily work is done: {card}");
            next = answer_and_next(&mut db, issued, "e2e4")?;
        }
        assert!(regular.is_empty());
        let after_regular = counts(&db, now)?.unwrap();
        assert_eq!(after_regular["new"], 0);
        assert_eq!(after_regular["reviews"], 0);
        assert_eq!(after_regular["immediate"], 1070);
        assert_eq!(after_regular["captured"], 70);
        assert_eq!(after_regular["games"], 1000);
        let daily = day(&db, &key)?.unwrap();
        assert_eq!(charged(&db, &daily, "opening")?, 1);
        assert_eq!(charged(&db, &daily, "tactic")?, 3);

        // More than one Order window of captures must be processed. Each
        // newly introduced capture waits for three other completed cards and
        // needs a fresh successful recall before scheduling.
        let mut visits = std::collections::HashMap::<String, usize>::new();
        let mut games_seen = 0;
        for _ in 0..(140 + 10) {
            let issued = next.take().expect("personal backlog is ready");
            let card = crate::study_store::test_attempt_card(&db, issued.attempt)?;
            let source: String = db.query_row(
                "SELECT tactic_source FROM prepared_queue WHERE card_id=?1",
                [&card], |row| row.get(0),
            )?;
            if source == "captured" {
                let visit = visits.entry(card.clone()).or_default();
                *visit += 1;
                assert!(*visit <= 2, "capture issued again after confirmation");
                assert!(!crate::capture_recall::waiting(&db, &card)?);
                assert!(crate::db::prior_review(&db, &card)?.is_none());
                next = answer_and_next(&mut db, issued, "e2e4")?;
                assert_eq!(crate::db::prior_review(&db, &card)?.is_some(), *visit == 2);
                if visits.len() == 70 && visits.values().all(|count| *count == 2) {
                    break;
                }
            } else {
                assert_eq!(source, "games");
                // The game lane gets a turn only when all remaining captures
                // are waiting on completion evidence, rather than ready.
                assert_eq!(visits.len(), 70);
                for (target, count) in &visits {
                    if *count == 1 {
                        assert!(crate::capture_recall::waiting(&db, target)?);
                    }
                }
                games_seen += 1;
                next = answer_and_next(&mut db, issued, "e2e4")?;
            }
        }
        assert_eq!(visits.len(), 70);
        assert!(visits.values().all(|count| *count == 2));
        let game = next.expect("game backlog follows all ready captures");
        let game_card = crate::study_store::test_attempt_card(&db, game.attempt)?;
        assert_eq!(db.query_row(
            "SELECT tactic_source FROM prepared_queue WHERE card_id=?1", [&game_card],
            |row| row.get::<_, String>(0),
        )?, "games");
        let after_captured = counts(&db, now)?.unwrap();
        assert_eq!(after_captured["immediate"], 1000 - games_seen);
        assert_eq!(after_captured["captured"], 0);
        assert_eq!(after_captured["games"], 1000 - games_seen);
        assert_eq!(charged(&db, &daily, "opening")?, 1);
        assert_eq!(charged(&db, &daily, "tactic")?, 3);
        Ok(())
    }

    #[test]
    fn unavailable_opening_work_leaves_personal_backlogs_available() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("preparing-before-backlogs.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        opening(&db, "Preparing opening", &["e2e4"])?;
        tactic(&db, "ordinary-new", None)?;
        tactic(&db, "ordinary-review", Some(now - 1))?;
        tactic(&db, "captured", None)?;
        db.execute("UPDATE cards SET tactic_captured=1 WHERE id='captured'", [])?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let opening_version = day(&db, &key)?.unwrap().openings;
        db.execute("UPDATE daily_day SET openings_version=NULL WHERE day=?1", [&key])?;
        order::prepare_test(&mut db, now)?;
        assert!(counts(&db, now)?.unwrap()["preparing"].as_bool().unwrap());

        let mut next = open_study(&mut db)?.unwrap();
        let mut ordinary = HashSet::new();
        for index in 0..2 {
            let card = crate::study_store::test_attempt_card(&db, next.attempt)?;
            assert!(matches!(card.as_str(), "ordinary-new" | "ordinary-review"));
            assert!(ordinary.insert(card));
            let after = Next { after: Some(next.attempt), dataset: Some(next.dataset.clone()) };
            review::answer(&mut db, AnswerIntentV1 {
                attempt: next.attempt,
                dataset: next.dataset,
                action: AnswerAction::Play("e2e4".into()),
            })?;
            order::prepare_test(&mut db, now)?;
            let result = review::next_at(&mut db, after, now);
            if index == 0 {
                next = result?.expect("ready regular tactics stay usable while openings prepare");
            } else {
                next = result?.expect("capture is ready while openings are unavailable");
            }
        }
        assert_eq!(crate::study_store::test_attempt_card(&db, next.attempt)?, "captured");
        review::answer(&mut db, AnswerIntentV1 {
            attempt: next.attempt,
            dataset: next.dataset,
            action: AnswerAction::Play("e2e4".into()),
        })?;

        db.execute(
            "UPDATE daily_day SET openings_version=?2 WHERE day=?1",
            (&key, opening_version),
        )?;
        order::prepare_test(&mut db, now)?;
        // Resume the accepted activity using its continuation address.
        let active = crate::study_store::current(&db)?.expect("accepted tactic stays resumable");
        let opening = review::next_at(&mut db, Next {
            after: Some(active.attempt), dataset: Some(active.dataset),
        }, now)?.expect("the newly ready opening precedes captures");
        assert_eq!(opening.kind, "opening");
        assert!(answer_and_next(&mut db, opening, "e2e4")?.is_none());
        Ok(())
    }

    #[test]
    fn pgn_capture_prepends_the_exact_puzzle_without_advancing_daily_work() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("pgn-priority.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        db.execute("UPDATE new_opening_settings SET tactic_limit=1", [])?;
        tactic(&db, "ordinary-new", None)?;
        tactic(&db, "ordinary-review", Some(now - 1))?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let active = open_study(&mut db)?.unwrap();
        let active_card = crate::study_store::test_attempt_card(&db, active.attempt)?;
        let state = |connection: &Connection| {
            connection.query_row(
                "SELECT q.selected,d.tactic_charged,d.mix_balance
                 FROM queue_state q CROSS JOIN daily_day d",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
            )
        };
        let before_capture = state(&db)?;
        let capture = |connection: &mut Connection, request: &str, pgn: &str| -> Result<String> {
            let command = crate::tactic_capture::Command::<crate::tactic_import::Input> {
                dataset: crate::db::dataset(connection)?,
                request: request.to_owned(),
                input: serde_json::from_value(json!({"pgn":pgn}))?,
            };
            let key = command.key("capture-pgn-v1")?;
            let prepared = crate::tactic_import::fixture(command.input)?;
            let accepted = key.apply_with(connection, &prepared, |tx, card| {
                queue_store::prepend_capture(tx, card, now)
            })?;
            let writes = connection.total_changes();
            assert_eq!(key.apply_with(connection, &prepared, |_, _| panic!("replayed capture"))?, accepted);
            assert_eq!(connection.total_changes(), writes);
            Ok(accepted["id"].as_str().unwrap().to_owned())
        };
        let latest = capture(&mut db, "00000000-0000-4000-8000-000000000001", "1. h4 d5 2. h5 *")?;
        let older = capture(&mut db, "00000000-0000-4000-8000-000000000002", "1. a4 d5 2. a5 *")?;
        assert_eq!(
            capture(&mut db, "00000000-0000-4000-8000-000000000003", "1. h4 d5 2. h5 *")?,
            latest
        );
        let learned = capture(&mut db, "00000000-0000-4000-8000-000000000004", "1. f4 d5 2. f5 *")?;
        for (game, card) in [("shared-latest", &latest), ("shared-older", &older), ("shared-learned", &learned)] {
            let day = day_at(now)?;
            crate::games::test_puzzle_game(&db, game, Some(&day))?;
            let route = crate::full_line_store::card_publication(&db, card)?.unwrap().route;
            let exercise = crate::full_line::PublishedExercise::from_source(
                "capture", card, "1".to_owned(), route,
            )?;
            let tx = db.transaction()?;
            crate::game_puzzles::link_exercise(
                &tx, game, 0, Some(day.parse()?), "Shared exercise", None, "e2e4", &exercise, false,
            )?;
            assert_eq!(
                crate::game_puzzles::enroll_issued(&tx, exercise.key(), exercise.version())?.as_ref(),
                Some(card),
            );
            tx.commit()?;
        }
        let withdraw = |connection: &mut Connection, game| -> Result<()> {
            let tx = connection.transaction()?;
            crate::game_puzzles::withdraw_material(&tx, game, 0)?;
            tx.commit()?;
            Ok(())
        };
        withdraw(&mut db, "shared-latest")?;
        let publication = crate::full_line_store::card_publication(&db, &learned)?.unwrap();
        let dataset = crate::db::dataset(&db)?;
        let game_play = crate::game_puzzles::start(&mut db, serde_json::from_value(json!({
            "dataset": dataset, "puzzle": publication.puzzle, "revision": publication.version,
            "request": "00000000-0000-4000-8000-000000000005", "practice": true,
        }))?)?;
        for (step, played) in [(0, "f2f4"), (2, "f4f5")] {
            let result = review::move_full_line_at(&mut db, crate::full_line::Move {
                dataset: dataset.clone(), play: game_play.play, step, played: Some(played.to_owned()),
            }, review::FullLineSurface::Tactics {
                first_card: crate::lichess_play::first_card,
            }, now)?;
            if step == 2 {
                assert!(matches!(result.view.result.unwrap().game_study, Some(crate::study::GamePuzzleStudyEffect::ReviewQueued)));
            }
        }
        // A capture solved through a linked game still requires confirmation.
        // Its three-other-card spacing is independent of the daily allowance.
        assert!(crate::db::prior_review(&db, &learned)?.is_none());
        assert!(crate::capture_recall::waiting(&db, &learned)?);

        assert_eq!(state(&db)?, before_capture);
        db.execute("UPDATE cards SET title=CAST(x'ff' AS TEXT) WHERE id=?1", [&latest])?;
        drop(db);
        let mut db = Database::init(&path)?;
        assert_eq!(open_study(&mut db)?.unwrap().attempt, active.attempt);
        let issued = answer_and_next(&mut db, active, "e2e4")?.unwrap();
        assert_eq!(crate::study_store::test_attempt_card(&db, issued.attempt)?, latest);
        assert!(crate::capture_recall::waiting(&db, &learned)?);
        let after_ordinary = state(&db)?;
        assert_eq!(after_ordinary.0, before_capture.0);

        let finish = |db: &mut Connection, issued: crate::study::Review, moves: [&str; 2]| -> Result<_> {
            let crate::study::Activity::FullLine { puzzle, .. } = issued.activity else {
                panic!("Expected the verified capture solution");
            };
            for (step, played) in [0, 2].into_iter().zip(moves) {
                review::move_full_line(db, crate::full_line::Move {
                    dataset: puzzle.dataset.clone(), play: puzzle.play, step,
                    played: Some(played.to_owned()),
                }, review::FullLineSurface::Study)?;
            }
            order::prepare_test(db, now)?;
            Ok(review::next_at(db, Next {
                after: Some(issued.attempt), dataset: Some(puzzle.dataset),
            }, now)?.unwrap())
        };
        let issued = finish(&mut db, issued, ["h2h4", "h4h5"])?;
        assert_eq!(crate::study_store::test_attempt_card(&db, issued.attempt)?, older);
        assert_eq!(state(&db)?, after_ordinary);
        assert!(crate::capture_recall::waiting(&db, &learned)?);
        withdraw(&mut db, "shared-older")?;
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_issued WHERE card_id=?1)",
            [&older], |row| row.get::<_, bool>(0),
        )?);
        let issued = finish(&mut db, issued, ["a2a4", "a4a5"])?;
        assert!(!crate::capture_recall::waiting(&db, &learned)?);
        assert_eq!(crate::study_store::test_attempt_card(&db, issued.attempt)?, learned);
        // A spaced recall advances Queue's selection counter. A newly inserted
        // capture leaves that counter alone. Both consume zero new-card quota.
        assert_eq!(state(&db)?, (after_ordinary.0 + 1, after_ordinary.1, after_ordinary.2));
        let issued = finish(&mut db, issued, ["f2f4", "f4f5"])?;
        assert!(crate::db::prior_review(&db, &learned)?.is_some());
        let expected = if active_card == "ordinary-new" { "ordinary-review" } else { "ordinary-new" };
        assert_eq!(crate::study_store::test_attempt_card(&db, issued.attempt)?, expected);
        Ok(())
    }

    #[test]
    fn personal_tactics_are_due_without_using_daily_allocations() -> Result<()> {
        use crate::{full_line::Move, tactic_capture, tactic_import};

        let root = tempfile::tempdir()?;
        let path = root.path().join("immediate-tactics.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        db.execute("UPDATE new_opening_settings SET tactic_limit=1", [])?;
        tactic(&db, "ordinary-new", None)?;
        tactic(&db, "ordinary-review", Some(now - 1))?;
        crate::games::test_puzzle_game(&db, "held", Some(&key))?;
        crate::games::test_puzzle_game(&db, "game-occurrence", Some(&key))?;
        tactic(&db, "held-game", None)?;
        db.execute(
            "UPDATE cards SET source_game_id='held',source_ply=0 WHERE id='held-game'",
            [],
        )?;
        catalog::publish_game_puzzle_day(&db, "held-game", Some(key.parse()?))?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;

        let daily_state = |db: &Connection| -> Result<(i64, i64, i64, i64)> {
            Ok(db.query_row(
                "SELECT tactic_charged,tactic_first_grades,mix_balance,
                   (SELECT count(*) FROM daily_due WHERE day=?1 AND generation=d.due_head)
                 FROM daily_day d WHERE day=?1",
                [&key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?)
        };
        let regular_tactics = |db: &Connection| -> Result<Vec<String>> {
            Ok(db
                .prepare(
                    "SELECT card_id FROM daily_new WHERE day=?1 AND kind='tactic' AND committed=0
                 AND generation=(SELECT tactic_new_head FROM daily_day WHERE day=?1)
                 ORDER BY ordinal",
                )?
                .query_map([&key], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        };
        let capture = |db: &mut Connection, ordinal: i32| -> Result<String> {
            let command = tactic_capture::Command::<tactic_import::Input> {
                dataset: crate::db::dataset(db)?,
                request: format!("00000000-0000-4000-8000-{ordinal:012}"),
                input: serde_json::from_value(json!({"pgn":"1. h4 d5 2. h5 *"}))?,
            };
            let key = command.key("capture-pgn-v1")?;
            let plan = tactic_import::fixture(command.input)?;
            let accepted = key.apply(db, &plan)?;
            let writes = db.total_changes();
            assert_eq!(key.apply(db, &plan)?, accepted);
            assert_eq!(db.total_changes(), writes);
            Ok(accepted["id"].as_str().unwrap().to_owned())
        };

        let before = daily_state(&db)?;
        let first = capture(&mut db, 1)?;
        let game = {
            let tx = db.transaction()?;
            let board = chess::position("")?;
            let fen = chess::fen(&board);
            let outcome = catalog::qualify_game_tactic(
                &tx,
                "game-occurrence",
                0,
                &fen,
                "d2d4",
                Some(&["e2e4".to_owned()]),
            )?;
            assert!(matches!(
                outcome,
                catalog::GameTacticQualification::Published
            ));
            let id = tx.query_row(
                "SELECT id FROM tactics WHERE game_id='game-occurrence'",
                [],
                |row| row.get::<_, String>(0),
            )?;
            let day = crate::games::archived_source_day(&tx, "game-occurrence")?;
            catalog::publish_game_puzzle_day(&tx, &id, day)?;
            tx.commit()?;
            id
        };

        let status = counts(&db, now)?.unwrap();
        assert_eq!(status["new"], 1, "publication keeps the regular lane ready");
        assert_eq!(status["reviews"], 1);
        assert_eq!(status["immediate"], 3);
        assert_eq!(status["captured"], 1);
        assert_eq!(status["games"], 2);
        // Requalifying an unseen result changes its version and the combined order only.
        db.execute(
            "UPDATE cards SET answers=json_array('e2e4','d2d4') WHERE id=?1",
            [&game],
        )?;
        assert_eq!(counts(&db, now)?.unwrap()["new"], 1);
        let tomorrow = day_at(now + 86_400)?;
        queue_store::hold_card(&db, "held-game", "tactic", Some(&tomorrow))?;
        let status = counts(&db, now)?.unwrap();
        assert_eq!(
            status["new"], 1,
            "burying a personal puzzle keeps the regular lane ready"
        );
        assert_eq!(status["reviews"], 1);
        assert_eq!(status["immediate"], 2);
        assert_eq!(status["captured"], 1);
        assert_eq!(status["games"], 1);
        // Ordinary late arrivals and game/capture display metadata cannot enter
        // either prepared lane. Reopening must retain both accepted publications.
        tactic(&db, "late-ordinary", None)?;
        db.execute(
            "UPDATE cards SET title=CAST(x'ff' AS TEXT) WHERE id IN (?1,?2)",
            (&first, &game),
        )?;
        drop(db);
        let mut db = Database::init(&path)?;
        prepare_test_day(&mut db, now)?;
        assert_eq!(daily_state(&db)?, before);
        assert_eq!(regular_tactics(&db)?, ["ordinary-new"]);
        let status = counts(&db, now)?.unwrap();
        assert_eq!(status["new"], 1);
        assert_eq!(status["reviews"], 1);
        assert_eq!(status["immediate"], 2);
        assert_eq!(status["captured"], 1);
        assert_eq!(status["games"], 1);

        let mut next = open_study(&mut db)?;
        let mut regular = HashSet::new();
        for _ in 0..2 {
            let issued = next.take().expect("ordinary daily work precedes personal puzzles");
            let card = crate::study_store::test_attempt_card(&db, issued.attempt)?;
            assert!(matches!(card.as_str(), "ordinary-new" | "ordinary-review"));
            assert!(regular.insert(card));
            next = answer_and_next(&mut db, issued, "e2e4")?;
        }
        assert_eq!(counts(&db, now)?.unwrap()["new"], 0);
        assert_eq!(counts(&db, now)?.unwrap()["reviews"], 0);
        let before_personal = daily_state(&db)?;
        let captured = next.expect("captured puzzle follows completed daily work");
        let issued_counts = counts(&db, now)?.unwrap();
        assert_eq!(issued_counts["captured"], 1, "the active capture stays in its source count");
        assert_eq!(issued_counts["games"], 1);
        assert_eq!(
            crate::study_store::test_attempt_card(&db, captured.attempt)?,
            first
        );
        let crate::study::Activity::FullLine { puzzle, .. } = captured.activity else {
            panic!("Capture must issue a full-line Study attempt");
        };
        let move_at = |step, played: &str| Move {
            dataset: puzzle.dataset.clone(),
            play: puzzle.play,
            step,
            played: Some(played.to_owned()),
        };
        let progress =
            review::move_full_line(&mut db, move_at(0, "h2h4"), review::FullLineSurface::Study)?;
        assert_eq!(progress.view.step, 2);
        assert!(progress.view.result.is_none() && progress.view.solution.is_none());
        assert!(crate::db::prior_review(&db, &first)?.is_none());
        let resumed = open_study(&mut db)?.unwrap();
        assert_eq!(resumed.attempt, captured.attempt);
        let completed =
            review::move_full_line(&mut db, move_at(2, "h4h5"), review::FullLineSurface::Study)?;
        assert!(matches!(
            completed.view.result.unwrap().rating,
            crate::learning::Rating::Good
        ));

        assert_eq!(daily_state(&db)?, before_personal);
        let status = counts(&db, now)?.unwrap();
        assert_eq!(status["new"], 0);
        assert_eq!(status["reviews"], 0);
        assert_eq!(status["immediate"], 2);
        assert_eq!(status["captured"], 1);
        assert_eq!(status["games"], 1);
        assert!(crate::capture_recall::waiting(&db, &first)?);
        assert!(crate::db::prior_review(&db, &first)?.is_none());
        order::prepare_test(&mut db, now)?;
        let game_review = review::next(
            &mut db,
            Next {
                after: Some(captured.attempt),
                dataset: Some(puzzle.dataset.clone()),
            },
        )?
        .unwrap();
        assert_eq!(
            crate::study_store::test_attempt_card(&db, game_review.attempt)?,
            game
        );
        let before_game = daily_state(&db)?;
        review::answer(
            &mut db,
            AnswerIntentV1 {
                dataset: puzzle.dataset.clone(),
                attempt: game_review.attempt,
                action: AnswerAction::Play("e2e4".into()),
            },
        )?;
        assert_eq!(daily_state(&db)?, before_game);
        assert_eq!(counts(&db, now)?.unwrap()["immediate"], 1);
        assert_eq!(counts(&db, now)?.unwrap()["captured"], 1);
        assert!(crate::capture_recall::waiting(&db, &first)?);
        assert_eq!(counts(&db, now)?.unwrap()["games"], 0);
        let schedule = crate::db::learning_snapshot(&db, &first)?;
        assert_eq!(capture(&mut db, 2)?, first);
        assert_eq!(crate::db::learning_snapshot(&db, &first)?, schedule);
        order::prepare_test(&mut db, now)?;
        let next = review::next(
            &mut db,
            Next {
                after: Some(game_review.attempt),
                dataset: Some(puzzle.dataset.clone()),
            },
        )?;
        assert!(next.is_none(), "late ordinary arrivals stay outside today's allocation");
        assert_eq!(daily_state(&db)?.0, 1);

        db.execute(
            "UPDATE learning SET due_at=?1 WHERE card_id=?2",
            (now - 1, &game),
        )?;
        let tomorrow = now + 86_400;
        prepare_test_day(&mut db, tomorrow)?;
        let scheduled_game = review::next_at(
            &mut db,
            Next {
                after: None,
                dataset: None,
            },
            tomorrow,
        )?
        .expect("the game puzzle is now offered as a scheduled review");
        assert_eq!(
            crate::study_store::test_attempt_card(&db, scheduled_game.attempt)?,
            game
        );
        Ok(())
    }

    #[test]
    fn capture_outside_todays_allocation_keeps_its_published_lane_fresh() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("unallocated-capture.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        db.execute("UPDATE new_opening_settings SET tactic_limit=1", [])?;
        tactic(&db, "!ordinary", None)?;
        tactic(&db, "zz-review", Some(now - 60))?;
        let command = crate::tactic_capture::Command::<crate::tactic_import::Input> {
            dataset: db::dataset(&db)?,
            request: "00000000-0000-4000-8000-000000000004".into(),
            input: serde_json::from_value(json!({"pgn":"1. h4 *"}))?,
        };
        let capture = command.key("capture-pgn-v1")?;
        let prepared = crate::tactic_import::fixture(command.input)?;
        let unallocated = crate::tactic_import::apply_authored(&mut db, &prepared)?.id;
        assert!("!ordinary" < unallocated.as_str());

        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let published = day(&db, &key)?.unwrap();
        let projection = |db: &Connection| -> Result<(String, i64, usize)> {
            Ok(db.query_row(
                "SELECT n.card_id,n.ordinal,d.tactic_charged
                 FROM daily_day d JOIN daily_new n
                 ON n.day=d.day AND n.generation=d.tactic_new_head
                 WHERE d.day=?1 AND n.kind='tactic' AND n.committed=0",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        };
        let allocation = projection(&db)?;
        assert_eq!(allocation.0, "!ordinary");
        assert_eq!(counts(&db, now)?.unwrap()["new"], 1);

        // An Add New draft can already include an ordinary exercise outside
        // the published allocation. Publish its staged rows only if the
        // captured membership remains valid.
        let mut expanded = published.clone();
        expanded.tactic_limit += 1;
        let mut staged = tactic_draft(&db, &expanded, clock(&db)?.tactics)?;
        assert_eq!(staged.selected[1].0.card, unallocated);
        let generation: i64 = db.query_row(
            "UPDATE daily_clock SET new_generation=new_generation+1 RETURNING new_generation",
            [],
            |r| r.get(0),
        )?;
        db.execute(
            "INSERT INTO daily_new_stage VALUES (?1,?2,'tactic',?3)",
            (generation, &key, now + 120),
        )?;
        insert_slots(&db, &key, "tactic", generation, 0, &staged.selected)?;
        staged.staged = Some(generation);
        assert!(draft_current(&db, &published, &staged)?);

        assert_eq!(capture.apply(&mut db, &prepared)?["id"], unallocated);
        let status = counts(&db, now)?.unwrap();
        assert_eq!(
            status["new"], 1,
            "Capture must keep unrelated new work ready"
        );
        assert_eq!(status["reviews"], 1);
        assert_eq!(status["immediate"], 1);
        assert_eq!(projection(&db)?, allocation);
        let current = day(&db, &key)?.unwrap();
        assert_eq!(current.tactic_head, published.tactic_head);
        assert!(ready_work(&db, &current)?.tactics);
        let tx = db.transaction_with_behavior(Immediate)?;
        assert!(!publish_slots(&tx, &published, &staged)?);
        tx.rollback()?;

        // Only the combined order needs rebuilding. Both ordinary lanes and
        // the personal work reach real Study without altering daily charges.
        let mut next = open_study(&mut db)?;
        let mut regular = HashSet::new();
        for _ in 0..2 {
            let issued = next.take().expect("ordinary daily work is ready");
            let card = crate::study_store::test_attempt_card(&db, issued.attempt)?;
            assert!(matches!(card.as_str(), "!ordinary" | "zz-review"));
            assert!(regular.insert(card));
            next = answer_and_next(&mut db, issued, "e2e4")?;
        }
        let issued = next.expect("personal capture follows ordinary daily work");
        assert_eq!(
            crate::study_store::test_attempt_card(&db, issued.attempt)?,
            unallocated
        );
        let crate::study::Activity::FullLine { puzzle, .. } = issued.activity else {
            panic!("Capture must issue its full-line puzzle");
        };
        review::move_full_line(
            &mut db,
            crate::full_line::Move {
                dataset: puzzle.dataset.clone(),
                play: puzzle.play,
                step: 0,
                played: Some("h2h4".to_owned()),
            },
            review::FullLineSurface::Study,
        )?;
        assert!(crate::capture_recall::waiting(&db, &unallocated)?);
        assert!(crate::db::prior_review(&db, &unallocated)?.is_none());
        order::prepare_test(&mut db, now)?;
        let next = review::next(
            &mut db,
            Next {
                after: Some(issued.attempt),
                dataset: Some(puzzle.dataset),
            },
        )?;
        assert!(next.is_none());
        assert_eq!(charged(&db, &current, "tactic")?, 1);
        Ok(())
    }

    #[test]
    fn capture_of_a_prepared_ordinary_tactic_releases_only_its_unissued_slot() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("capture-dedup.sqlite3"))?;
        let now = Utc::now().timestamp();
        db.execute("UPDATE new_opening_settings SET tactic_limit=2", [])?;
        let command = crate::tactic_capture::Command::<crate::tactic_import::Input> {
            dataset: db::dataset(&db)?,
            request: "00000000-0000-4000-8000-000000000003".into(),
            input: serde_json::from_value(json!({"pgn":"1. h4 *"}))?,
        };
        let key = command.key("capture-pgn-v1")?;
        let prepared = crate::tactic_import::fixture(command.input)?;
        let ordinary = crate::tactic_import::apply_authored(&mut db, &prepared)?.id;
        tactic(&db, "z-ordinary", None)?;
        tactic(&db, "zz-next", None)?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let slots = |db: &Connection| -> Result<Vec<String>> {
            Ok(db
                .prepare(
                    "SELECT n.card_id FROM daily_day d JOIN daily_new n ON n.day=d.day
                 AND n.generation=d.tactic_new_head WHERE n.kind='tactic' AND n.committed=0
                 ORDER BY n.ordinal",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        };
        assert_eq!(slots(&db)?, [ordinary.as_str(), "z-ordinary"]);
        let reply = key.apply(&mut db, &prepared)?;
        assert_eq!(reply["id"], ordinary);
        prepare_test_day(&mut db, now)?;
        assert_eq!(slots(&db)?, ["z-ordinary", "zz-next"]);
        let mut next = open_study(&mut db)?;
        for expected in ["z-ordinary", "zz-next"] {
            let issued = next.take().expect("replacement ordinary allocation is ready");
            assert_eq!(crate::study_store::test_attempt_card(&db, issued.attempt)?, expected);
            next = answer_and_next(&mut db, issued, "e2e4")?;
        }
        let issued = next.expect("converted capture follows the replacement allocation");
        assert_eq!(
            crate::study_store::test_attempt_card(&db, issued.attempt)?,
            ordinary
        );
        assert_eq!(
            charged(&db, &day(&db, &day_at(now)?)?.unwrap(), "tactic")?,
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn game_offer_scan_continues_after_optional_checkpoint_writer_expires() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("game-checkpoint-expiry.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let day = day_at(now)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        let root = chess::position_id(&chess::position("")?);
        let mut first_goal = 0;
        for (name, san, movement) in [("First", "e4", "e2e4"), ("Later", "d4", "d2d4")] {
            let line = catalog::save_opening(&db, &catalog::OpeningInput {
                name: name.into(),
                color: "white".into(),
                route: chess::parse_gap_pgn(&format!("1. {san} *"))?.main,
                start_at: 0,
            }, None)?;
            let card = db.query_row(
                "SELECT id FROM active_cards WHERE answers=json_array(?1)",
                [movement], |row| row.get::<_, String>(0),
            )?;
            let epoch = crate::opening_catalog::reply_epoch(&db, &card)?.context("active opening reply")?;
            let route = crate::opening_catalog::MissRoute {
                line,
                root: root.clone(),
                moves: vec![movement.into()],
            };
            let (goal, _) = game_openings::accept(&db, &card, epoch, &route)?;
            if first_goal == 0 {
                first_goal = goal;
                for index in 0..11 {
                    game_openings::accept(&db, &card, epoch, &crate::opening_catalog::MissRoute {
                        line: format!("retired-fixture-{index}"),
                        ..route.clone()
                    })?;
                }
            }
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_required_test_day(&mut db, now)?;
        let writer = Writer::start(Database::open(&path)?, None)?;
        let (_running, stop) = tokio::sync::watch::channel(false);
        let quantum = Quantum::default();
        let (occupied, started) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let busy = writer.clone();
        let holder = tokio::spawn(async move {
            busy.foreground(move |_| {
                let _ = occupied.send(());
                blocked.recv_timeout(Duration::from_secs(3))?;
                Ok(())
            }).await
        });
        started.await?;
        let previous = game_openings::EXPIRE_GOAL.with(|goal| goal.replace(first_goal));
        let later: Result<serde_json::Value> = async {
            let missed = game_openings::turn(&path, &writer, &stop, day.clone(), &quantum).await;
            release.send(())?;
            holder.await??;
            assert!(matches!(missed, Err(error) if error.is::<crate::writer::Unavailable>()));
            assert_eq!(db.query_row("SELECT count(*) FROM study_order_game_scan", [], |row| row.get::<_, usize>(0))?, 0);

            assert!(matches!(
                game_openings::turn(&path, &writer, &stop, day.clone(), &quantum).await?,
                game_openings::Outcome::Offered,
            ), "the next available writer turn must reach the later goal");
            let view = review::next_at(&mut db, Next { after: None, dataset: None }, now)?
                .context("the later Game offer")?;
            Ok(serde_json::to_value(view)?)
        }.await;
        game_openings::EXPIRE_GOAL.with(|goal| goal.set(previous));

        let later = later?;
        assert_eq!(later["opening"]["guide"], "d2d4");
        review::opening_command_at(&mut db, serde_json::from_value(json!({
            "dataset": later["dataset"],
            "run": later["opening"]["run"],
            "revision": later["opening"]["revision"],
            "action": {"kind":"leave"}
        }))?, now)?;
        assert!(matches!(
            game_openings::turn(&path, &writer, &stop, day, &quantum).await?,
            game_openings::Outcome::Offered,
        ));
        let view = review::next_at(&mut db, Next { after: None, dataset: None }, now)?
            .context("the first Game goal after the scan wraps")?;
        assert_eq!(serde_json::to_value(view)?["opening"]["guide"], "e2e4");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn correction_worker_waits_for_committed_goal_and_authoring_changes() -> Result<()> {
        use game_openings::correction_count::{self, Availability};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("correction-wake.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        let line = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Wake fixture".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 *")?.main,
            start_at: 0,
        }, None)?;
        let card: String = db.query_row("SELECT id FROM active_cards", [], |row| row.get(0))?;
        let epoch = crate::opening_catalog::reply_epoch(&db, &card)?.context("Published reply")?;
        let route = crate::opening_catalog::MissRoute {
            line,
            root: chess::position_id(&chess::position("")?),
            moves: vec!["e2e4".into()],
        };
        while !queue_store::seed_batch(&mut db)? {}
        prepare_required_test_day(&mut db, now)?;
        let (shutdown, stop) = tokio::sync::watch::channel(false);
        let (writer, durable) = Writer::start_joinable(Database::open(&path)?, None, stop.clone())?;
        let guard = WorkerSqlGuard::default();
        let worker_guard = guard.clone();
        let worker = writer.clone();
        let path = path.clone();
        let scheduler = tokio::task::spawn_blocking(move || {
            SCHEDULER_SQL_GUARD.with(|current| current.replace(Some(worker_guard)));
            let result = run(&path, worker, stop);
            SCHEDULER_SQL_GUARD.with(|current| current.replace(None));
            result
        });

        let result: Result<()> = async {
            let reads = || guard.0.lock().unwrap().correction_reads;
            tokio::time::timeout(Duration::from_secs(3), async {
                while reads() == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await?;
            let initial = reads();
            writer.foreground(|db| {
                db.execute("UPDATE daily_clock SET authoring=authoring+1", [])?;
                Ok(())
            }).await?;
            tokio::time::timeout(Duration::from_secs(3), async {
                while reads() == initial {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await?;
            tokio::time::sleep(Duration::from_millis(250)).await;
            let idle = reads();
            writer.foreground({
                let card = card.clone();
                move |db| {
                    db.execute("UPDATE cards SET title='Irrelevant rename' WHERE id=?1", [&card])?;
                    Ok(())
                }
            }).await?;
            tokio::time::sleep(Duration::from_millis(1150)).await;
            assert_eq!(reads(), idle, "the idle lane must neither poll nor react to a display edit");

            let (inserted, uncommitted) = tokio::sync::oneshot::channel();
            let (commit, held) = std::sync::mpsc::channel();
            let add = writer.submit(false, move |db| {
                let tx = db.transaction()?;
                let (goal, _) = game_openings::accept(&tx, &card, epoch, &route)?;
                inserted.send(()).map_err(|_| anyhow::anyhow!("Missing test observer"))?;
                held.recv_timeout(Duration::from_secs(3))?;
                tx.commit()?;
                Ok(goal)
            })?;
            uncommitted.await?;
            assert_eq!(correction_count::read(&db, now)?.availability, Availability::Exact { count: 0 });
            assert_eq!(reads(), idle, "a writer still inside its transaction cannot wake the lane");
            commit.send(())?;
            let goal = add.wait().await?;
            let witness = || -> Result<Option<i64>> {
                Ok(db.query_row(
                    "SELECT authoring FROM opening_correction_route WHERE goal=?1",
                    [goal], |row| row.get(0),
                ).optional()?)
            };
            let published = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let Some(published) = witness()? {
                        return Ok::<_, anyhow::Error>(published);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await??;
            assert_eq!(correction_count::read(&db, now)?.availability, Availability::Exact { count: 1 });

            let updated = writer.foreground(|db| {
                db.execute("UPDATE daily_clock SET authoring=authoring+1", [])?;
                Ok(db.query_row("SELECT authoring FROM daily_clock WHERE singleton=1", [], |row| row.get::<_, i64>(0))?)
            }).await?;
            assert!(updated > published);
            tokio::time::timeout(Duration::from_secs(3), async {
                while witness()? != Some(updated) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok::<_, anyhow::Error>(())
            }).await??;
            assert_eq!(correction_count::read(&db, now)?.availability, Availability::Exact { count: 1 });
            assert_worker_guard(&guard);
            Ok(())
        }.await;
        shutdown.send_replace(true);
        scheduler.await??;
        writer.close();
        tokio::task::spawn_blocking(move || durable.join().expect("writer panicked")).await??;
        result
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn game_offer_worker_publishes_under_its_own_sql_capability() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("guarded-game-offer.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        let base = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Authored prefix".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 *")?.main,
            start_at: 0,
        }, None)?;
        let line = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Continuation after the prefix".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
            start_at: 2,
        }, Some(&base))?;
        use pgn_reader::shakmaty::Position;
        let mut board = chess::position("")?;
        board.play_unchecked(chess::parse_move(&board, "e2e4")?);
        let lead_ins = board.legal_moves().into_iter().flat_map(|opponent| {
            let mut position = board.clone();
            position.play_unchecked(opponent);
            position.play_unchecked(chess::parse_move(&position, "g1f3").expect("safe learner route"));
            position.legal_moves().into_iter().map(move |reply| {
                ["e2e4".into(), chess::uci(opponent), "g1f3".into(), chess::uci(reply)].to_vec()
            })
        });
        for moves in lead_ins.take(129) {
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: "Additional authored continuation".into(),
                color: "white".into(),
                route: chess::Route { fen: String::new(), moves },
                start_at: 2,
            }, Some(&base))?;
        }
        let root: String = db.query_row(
            "SELECT drill_root FROM opening_catalog_line WHERE line=?1",
            [&line], |row| row.get(0),
        )?;
        assert!(matches!(
            catalog::published_authorizes_prefix(&db, &base, "white", &root, &["e2e4".into()]),
            Err(error) if error.is::<catalog::RouteUnavailable>()
        ), "the first prefix page cannot confirm the authorizing line");

        let card = db.query_row(
            "SELECT c.id FROM active_cards c JOIN opening_reply_line r ON r.card=c.id
             WHERE r.line=?1 AND c.answers=json_array('g1f3')",
            [&line], |row| row.get::<_, String>(0),
        )?;
        let epoch = crate::opening_catalog::reply_epoch(&db, &card)?.context("Current reply")?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_required_test_day(&mut db, now)?;
        let prior_counts = review::counts(&mut db)?.context("Study header before the offer")?;
        assert_eq!(prior_counts["new"], 0);
        assert_eq!(prior_counts["order_has_work"], false);
        let route = crate::opening_catalog::MissRoute {
            line,
            root: chess::position_id(&chess::position("")?),
            moves: ["e2e4", "e7e5", "g1f3"].map(str::to_owned).to_vec(),
        };
        game_openings::accept(&db, &card, epoch + 1, &route)?;

        let writer = Writer::start(Database::open(&path)?, None)?;
        let idle_guard = WorkerSqlGuard::default();
        let observed_idle = idle_guard.clone();
        let idle_writer = writer.clone();
        let idle_path = path.clone();
        let (idle, delay) = tokio::task::spawn_blocking(move || {
            SCHEDULER_SQL_GUARD.with(|current| current.replace(Some(observed_idle)));
            let _lane = guard_scheduler_lane(Lane::GameOpening);
            let (_running, stop) = tokio::sync::watch::channel(false);
            let delay = std::cell::Cell::new(Duration::ZERO);
            let quantum = Quantum::default();
            quantum.start(Lane::GameOpening);
            let idle = tokio::runtime::Handle::current().block_on(turn_controlled(
                &idle_path, Preparation::Required(&idle_writer, &stop), now, Lane::GameOpening,
                &RefCell::new(None), &RefCell::new(None), &quantum, &delay,
            ));
            SCHEDULER_SQL_GUARD.with(|current| current.replace(None));
            (idle, delay.get())
        }).await?;
        assert!(!idle?);
        assert_eq!(delay, Duration::from_secs(60));
        {
            let observed = idle_guard.0.lock().unwrap();
            assert!(observed.reader_checks > 0 && observed.denied.is_empty());
            assert_eq!(observed.writer_checks, 0,
                "an exhausted Game scan with no checkpoint change must skip the writer");
        }

        let deferred_fixture = directory.path().join("deferred-prefix.sqlite3");
        db.execute("VACUUM INTO ?1", [deferred_fixture.to_str().context("disposable path")?])?;
        let mut deferred = Database::init(&deferred_fixture)?;
        let (deep, _) = game_openings::accept(&deferred, &card, epoch, &route)?;
        let direct_line = catalog::save_opening(&deferred, &catalog::OpeningInput {
            name: "Direct correction".into(),
            color: "white".into(),
            route: chess::parse_gap_pgn("1. d4 *")?.main,
            start_at: 0,
        }, None)?;
        let direct_card: String = deferred.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('d2d4')",
            [], |row| row.get(0),
        )?;
        let direct_epoch = crate::opening_catalog::reply_epoch(&deferred, &direct_card)?.context("Direct reply")?;
        let (direct, _) = game_openings::accept(&deferred, &direct_card, direct_epoch, &crate::opening_catalog::MissRoute {
            line: direct_line,
            root: route.root.clone(),
            moves: vec!["d2d4".into()],
        })?;
        while !queue_store::seed_batch(&mut deferred)? {}
        prepare_required_test_day(&mut deferred, now)?;
        use game_openings::correction_count::{self, Availability};
        let prior_expiry = game_openings::EXPIRE_GOAL.with(|expired| expired.replace(deep));
        let expired_first: Result<()> = (|| {
            for _ in 0..2 {
                deferred.execute("DELETE FROM opening_correction_route WHERE goal=?1", [direct])?;
                correction_count::prepare_test_with(&mut deferred, &Quantum::default())?;
                assert_eq!(correction_count::read(&deferred, now)?.availability, Availability::Limited { at_least: 1 },
                    "a whole-goal timeout cannot hide a later eligible correction");
                deferred.execute("UPDATE opening_correction_route SET retry_after=1 WHERE goal=?1", [deep])?;
            }
            Ok(())
        })();
        game_openings::EXPIRE_GOAL.with(|expired| expired.set(prior_expiry));
        expired_first?;
        deferred.execute("DELETE FROM opening_correction_route", [])?;

        let original_pages = game_openings::PREFIX_TEST_PAGES.with(|limit| limit.replace(1));
        let quantum = Quantum::default();
        let slow_first: Result<()> = (|| {
            for _ in 0..2 {
                correction_count::prepare_test_with(&mut deferred, &quantum)?;
                assert_eq!(correction_count::read(&deferred, now)?.availability, Availability::Limited { at_least: 1 });
            }
            game_openings::prepare_test(&mut deferred, now)?;
            let view = review::next_at(&mut deferred, Next { after: None, dataset: None }, now)?
                .context("The ready correction after the deferred one")?;
            assert_eq!(serde_json::to_value(view)?["opening"]["guide"], "d2d4");
            deferred.execute("UPDATE opening_correction_route SET retry_after=1 WHERE goal=?1", [deep])?;
            correction_count::prepare_test_with(&mut deferred, &quantum)?;
            assert_eq!(correction_count::read(&deferred, now)?.availability, Availability::Exact { count: 2 });
            Ok(())
        })();
        game_openings::PREFIX_TEST_PAGES.with(|limit| limit.set(original_pages));
        slow_first?;

        let current_card = card.clone();
        writer.foreground(move |connection| game_openings::accept(connection, &current_card, epoch, &route)).await?;
        let guard = WorkerSqlGuard::default();
        let observed_guard = guard.clone();
        let worker = writer.clone();
        let worker_path = path.clone();
        let published = tokio::task::spawn_blocking(move || {
            SCHEDULER_SQL_GUARD.with(|current| current.replace(Some(observed_guard)));
            let _lane = guard_scheduler_lane(Lane::GameOpening);
            let result = turn(&worker_path, &worker, now, Lane::GameOpening, &mut None);
            SCHEDULER_SQL_GUARD.with(|current| current.replace(None));
            result
        }).await?;
        let published = published.with_context(|| {
            format!("Game turn SQL denials: {:?}", guard.0.lock().unwrap().denied)
        })?;
        assert_worker_guard(&guard);
        assert!(published, "The bounded Game turn must publish");
        {
            let observed = guard.0.lock().unwrap();
            assert!(observed.accessed.contains(&(Lane::GameOpening, false)));
            assert!(observed.accessed.contains(&(Lane::GameOpening, true)));
        }
        let corrections_guard = WorkerSqlGuard::default();
        let observed = corrections_guard.clone();
        let corrections_writer = writer.clone();
        let corrections_path = path.clone();
        let corrected = tokio::task::spawn_blocking(move || {
            SCHEDULER_SQL_GUARD.with(|current| current.replace(Some(observed)));
            let _lane = guard_scheduler_lane(Lane::OpeningCorrectionCount);
            let result = turn(&corrections_path, &corrections_writer, now, Lane::OpeningCorrectionCount, &mut None);
            SCHEDULER_SQL_GUARD.with(|current| current.replace(None));
            result
        }).await?;
        assert!(corrected.with_context(|| {
            format!("Correction count projection SQL denials: {:?}", corrections_guard.0.lock().unwrap().denied)
        })?);
        assert_worker_guard(&corrections_guard);
        assert_eq!(
            game_openings::correction_count::read(&db, now)?.availability,
            game_openings::correction_count::Availability::Exact { count: 1 },
        );

        let unauthorized = Database::read(&path)?;
        install_worker_guard(&unauthorized, Lane::OpeningCorrectionCount, WorkerSqlGuard::default(), false);
        for query in [
            "SELECT title,context FROM opening_catalog_reply",
            "SELECT title,context,source_game_id FROM catalog_visible_cards",
            "SELECT source_game_id FROM cards",
        ] {
            assert!(unauthorized.prepare(query).is_err(), "the correction worker cannot read display or Game metadata");
        }

        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Select | AuthAction::Transaction { .. } => Authorization::Allow,
            AuthAction::Function { function_name: "count" | "sum" | "coalesce" } => Authorization::Allow,
            AuthAction::Read { table_name: "study_order_entry", column_name: "generation" | "ordinal" } =>
                Authorization::Allow,
            AuthAction::Read { table_name: "pending", column_name: "" } if event.database_name.is_none() =>
                Authorization::Allow,
            AuthAction::Read {
                table_name: "prepared_queue",
                column_name: "card_id" | "due_at" | "tactic_source" | "active" | "kind" |
                    "reserved" | "tactic_hold_until" | "game_played_day",
            } | AuthAction::Read { table_name: "active_cards", column_name: "id" } =>
                Authorization::Allow,
            AuthAction::Read {
                table_name: "metadata" | "daily_day" | "daily_clock" | "daily_due" |
                    "daily_new_size" | "daily_new_unlock" | "new_opening_settings" | "study_card_holds" |
                    "study_order_state" | "queue_pending" | "queue_issued" | "opening_game_lease",
                ..
            } => Authorization::Allow,
            AuthAction::Read { .. } if matches!(event.accessor, Some("active_cards" | "catalog_visible_cards")) =>
                Authorization::Allow,
            _ => {
                eprintln!("Unexpected Study count capability: {event:?}");
                Authorization::Deny
            }
        }));
        let writes = db.total_changes();
        let offered = review::counts(&mut db)?.context("Study header with the offer")?;
        assert_eq!(offered["order_has_work"], true);
        for field in ["new", "reviews", "captured", "games", "immediate"] {
            assert_eq!(offered[field], prior_counts[field]);
        }
        assert_eq!(db.total_changes(), writes);
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        let next = review::next_at(&mut db, Next { after: None, dataset: None }, now)?
            .context("Published Game prompt")?;
        assert_eq!(serde_json::to_value(next)?["opening"]["guide"], "e2e4");
        assert_eq!(review::counts(&mut db)?.unwrap()["new"], 0, "issuing a free introduction keeps the daily count");

        let forbidden = WorkerSqlGuard::default();
        install_worker_guard(&db, Lane::GameOpening, forbidden.clone(), false);
        for query in [
            "SELECT result FROM attempts WHERE id=1",
            "SELECT card FROM opening_route_miss WHERE line=?1",
            "SELECT answer_version FROM opening_route_miss WHERE line=?1",
            "SELECT reply_epoch FROM opening_route_miss WHERE line=?1",
            "SELECT epoch FROM opening_catalog_line_epoch WHERE line=?1",
            "SELECT epoch FROM active_opening_route_identity WHERE id=?1",
        ] {
            assert!(db.prepare(query).is_err(), "Game offer cannot prepare {query}");
        }
        assert_eq!(forbidden.0.lock().unwrap().denied.len(), 6);
        let forbidden_write = WorkerSqlGuard::default();
        install_worker_guard(&db, Lane::GameOpening, forbidden_write.clone(), true);
        assert!(db.execute("DELETE FROM learning WHERE card_id=?1", [&card]).is_err());
        assert_eq!(forbidden_write.0.lock().unwrap().denied.len(), 1);
        writer.close();
        Ok(())
    }

    #[test]
    fn first_game_tactic_answer_keeps_its_prepared_successor() -> Result<()> {
        for action in [AnswerAction::Play("e2e4".into()), AnswerAction::Reveal] {
            check_game_tactic_successor(action)?;
        }
        Ok(())
    }

    fn check_game_tactic_successor(action: AnswerAction) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("retained-order.sqlite3"))?;
        let now = Utc::now().timestamp();
        let day = day_at(now)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        for card in ["game-first", "game-second"] {
            crate::games::test_puzzle_game(&db, card, Some(&day))?;
            tactic(&db, card, None)?;
            db.execute("UPDATE cards SET source_game_id=?1,source_ply=0 WHERE id=?1", [card])?;
            catalog::publish_game_puzzle_day(&db, card, Some(day.parse()?))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let first = review::next_at(&mut db, Next { after: None, dataset: None }, now)?
            .context("Missing first exercise")?;
        assert_eq!(crate::study_store::test_attempt_card(&db, first.attempt)?, "game-first");
        let command = || AnswerIntentV1 {
            dataset: first.dataset.clone(),
            attempt: first.attempt,
            action: action.clone(),
        };
        let accepted = review::answer(&mut db, command())?;
        let before = db.total_changes();
        assert_eq!(serde_json::to_value(review::answer(&mut db, command())?)?, serde_json::to_value(accepted)?);
        assert_eq!(db.total_changes(), before);
        review::complete_test_correction(&mut db, &first.dataset, first.attempt)?;
        let second = review::next_at(&mut db, Next { after: Some(first.attempt), dataset: Some(first.dataset) }, now)?
            .context("Accepted answer must leave the successor ready")?;
        assert_eq!(crate::study_store::test_attempt_card(&db, second.attempt)?, "game-second");
        if action == AnswerAction::Reveal {
            assert!(db.query_row(
                "SELECT available_after>selected FROM queue_pending CROSS JOIN queue_state WHERE card_id='game-first'",
                [],
                |row| row.get::<_, bool>(0),
            )?);
            assert!(order::head(&db, &day).unwrap_err().is::<Preparing>());
        }
        Ok(())
    }

    #[test]
    fn immediate_tactics_preserve_regular_kind_alternation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("personal-tactic-order.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        opening(&db, "Opening A", &["e2e4"])?;
        opening(&db, "Opening B", &["d2d4"])?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,?1,?1 FROM cards WHERE kind='opening'",
            [now - 1],
        )?;
        tactic(&db, "regular-tactic", Some(now - 1))?;
        for card in ["game-a", "game-b", "game-c"] {
            crate::games::test_puzzle_game(&db, card, Some(&day_at(now)?))?;
            tactic(&db, card, None)?;
            db.execute(
                "UPDATE cards SET source_game_id=?1,source_ply=0 WHERE id=?1",
                [card],
            )?;
            catalog::publish_game_puzzle_day(&db, card, Some(day_at(now)?.parse()?))?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;

        for expected in ["opening", "regular-tactic", "opening", "game-a", "game-b", "game-c"] {
            let entry = queue_store::select(&db, now)?.unwrap();
            if expected == "opening" {
                assert_eq!(entry.kind, expected);
            } else {
                assert_eq!(entry.card, expected);
            }
            if expected.starts_with("game-") {
                db.execute(
                    "INSERT INTO learning VALUES (?1,1,1,?2,?3)",
                    (&entry.card, now, now + 86_400),
                )?;
            }
            queue_store::finish(&db, entry.work, true, now)?;
            if expected == "game-b" {
                drop(db);
                db = Database::init(&path)?;
                db.execute("UPDATE study_order_state SET basis=NULL", [])?;
                order::prepare_test(&mut db, now)?;
            }
        }
        Ok(())
    }

    #[test]
    fn opening_commitment_and_hold_need_no_tactic_intake_facts() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("opening-hold.sqlite3"))?;
        let now = Utc::now().timestamp();
        opening(&db, "Opening", &["e2e4"])?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let selected = queue_store::select(&db, now)?.unwrap();
        assert_eq!(selected.kind, "opening");
        let tomorrow = day_at(now + 86_400)?;
        db.execute("INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
            VALUES('unrelated-capture','tactic','Capture control','white',?1,'capture-control',json_array('e2e4'),1)",
            [chess::fen(&chess::position("")?)])?;
        crate::capture_recall::restart(&db, "unrelated-capture", 0)?;
        queue_store::enqueue_capture_recall(&db, "unrelated-capture", now)?;
        // SQLite prepares tactic-only trigger bodies before testing their
        // conditions. Permit only the precise Store projection expansion;
        // poison actual projection mutation to prove the opening hold is independent.
        db.execute_batch("CREATE TRIGGER forbid_capture_candidate_insert BEFORE INSERT ON capture_recall_candidates
            BEGIN SELECT RAISE(ABORT,'Opening hold changed a captured confirmation'); END;
            CREATE TRIGGER forbid_capture_candidate_update BEFORE UPDATE ON capture_recall_candidates
            BEGIN SELECT RAISE(ABORT,'Opening hold changed a captured confirmation'); END;
            CREATE TRIGGER forbid_capture_candidate_delete BEFORE DELETE ON capture_recall_candidates
            BEGIN SELECT RAISE(ABORT,'Opening hold changed a captured confirmation'); END;")?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| {
            if let Some(allowed) = crate::capture_recall::candidate_projection_access(event) {
                return if allowed { Authorization::Allow } else {
                    eprintln!("Unexpected hold projection capability: {event:?}");
                    Authorization::Deny
                };
            }
            match event.action {
                AuthAction::Read {
                    table_name: "prepared_queue",
                    column_name: "tactic_source",
                }
                | AuthAction::Read { table_name: "capture_recall_candidates" | "capture_recall_candidate_input", .. }
                | AuthAction::Insert { table_name: "capture_recall_candidates" }
                | AuthAction::Update { table_name: "capture_recall_candidates", .. }
                | AuthAction::Delete { table_name: "capture_recall_candidates" } => Authorization::Deny,
                _ => Authorization::Allow,
            }
        }));
        assert!(db.prepare("SELECT tactic_source FROM prepared_queue").is_err());
        assert!(db.prepare("SELECT card_id FROM capture_recall_candidate_input").is_err());
        assert!(db.prepare("DELETE FROM capture_recall_candidates").is_err());
        assert!(has_unseen_opening_commitment(&db)?);
        queue_store::hold_card(&db, &selected.card, "opening", Some(&tomorrow))?;
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(db.query_row("SELECT card_id,started_at_completion FROM capture_recall_candidates",
            [], |row| Ok((row.get::<_,String>(0)?,row.get::<_,Option<i64>>(1)?)))?, ("unrelated-capture".into(),Some(0)));
        assert!(crate::capture_recall::waiting(&db, "unrelated-capture")?);
        Ok(())
    }

    #[test]
    fn schema_69_game_puzzle_recency_filters_study_and_the_game_backlog() -> Result<()> {
        use crate::queue_store::TacticSource;

        let root = tempfile::tempdir()?;
        let path = root.path().join("retained-game-window.sqlite3");
        let mut db = Database::predecessor(&path, 69)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let first = game_puzzle_start(&key)?;
        let first_day = first.parse::<NaiveDate>()?;
        let expired = first_day.pred_opt().unwrap().to_string();
        let tomorrow = key.parse::<NaiveDate>()?.succ_opt().unwrap().to_string();
        db.execute("UPDATE new_opening_settings SET tactic_limit=0", [])?;
        for (card, played, due) in [
            ("a-old-intro", Some(expired.as_str()), None),
            ("b-unknown", None, None),
            ("c-future", Some(tomorrow.as_str()), None),
            ("d-invalid", Some("2026.02.30"), None),
            ("d-mixed", Some(&key.replacen('-', ".", 1)), None),
            ("e-boundary", Some(first.as_str()), None),
            ("f-old-review", Some(expired.as_str()), Some(now - 2)),
            ("g-recent-review", Some(key.as_str()), Some(now - 1)),
        ] {
            crate::games::test_puzzle_game(&db, card, played)?;
            tactic(&db, card, due)?;
            db.execute(
                "UPDATE cards SET source_game_id=?1,source_ply=0 WHERE id=?1",
                [card],
            )?;
        }
        db.execute(
            "UPDATE games SET occurrence=json_array(?1,NULL,NULL) WHERE id='e-boundary'",
            [&first],
        )?;
        db.execute(
            "UPDATE games SET played_on=?1 WHERE id='e-boundary'",
            [&expired],
        )?;
        // The fixture reviews must remain due under the migrated retention rule.
        db.execute("UPDATE learning SET last_at=?1", [now - 7*86400])?;
        while !queue_store::seed_batch(&mut db)? {}
        drop(db);

        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        db.execute(
            "UPDATE cards SET title=CAST(x'ff' AS TEXT) WHERE kind='tactic'",
            [],
        )?;
        let old_review = crate::db::learning_snapshot(&db, "f-old-review")?;
        let verify_counts = |db: &Connection, immediate, reviews| -> Result<()> {
            let status = counts(db, now)?.unwrap();
            assert_eq!(status["immediate"], immediate);
            assert_eq!(status["reviews"], reviews);
            Ok(())
        };
        prepare_test_day(&mut db, now)?;
        verify_counts(&db, 1, 1)?;
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "games" | "game_puzzle_day",
                ..
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let dataset = crate::db::dataset(&db)?;
        let next = |after| Next {
            after,
            dataset: Some(dataset.clone()),
        };
        let scheduled = review::next_at(&mut db, next(None), now)?.unwrap();
        assert_eq!(
            crate::study_store::test_attempt_card(&db, scheduled.attempt)?,
            "g-recent-review"
        );
        review::answer(
            &mut db,
            AnswerIntentV1 {
                dataset: dataset.clone(),
                attempt: scheduled.attempt,
                action: AnswerAction::Play("e2e4".into()),
            },
        )?;
        let boundary = review::next_at(&mut db, next(Some(scheduled.attempt)), now)?.unwrap();
        assert_eq!(
            crate::study_store::test_attempt_card(&db, boundary.attempt)?,
            "e-boundary"
        );
        assert_eq!(
            review::next_requested(&mut db, (next(None), Some(TacticSource::Games)))?
                .unwrap()
                .attempt,
            boundary.attempt
        );
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        db.execute(
            "UPDATE games SET occurrence='[null,null,null]' WHERE id='e-boundary'",
            [],
        )?;
        let corrected = crate::games::archived_source_day(&db, "e-boundary")?;
        catalog::publish_game_puzzle_day(&db, "e-boundary", corrected)?;
        let answer = || AnswerIntentV1 {
            dataset: dataset.clone(),
            attempt: boundary.attempt,
            action: AnswerAction::Play("e2e4".into()),
        };
        let receipt = review::answer(&mut db, answer())?;
        assert_eq!(
            serde_json::to_value(receipt)?,
            serde_json::to_value(review::answer(&mut db, answer())?)?
        );

        assert!(
            review::next_requested(
                &mut db,
                (next(Some(boundary.attempt)), Some(TacticSource::Games))
            )?
            .is_none()
        );
        assert_eq!(
            crate::db::learning_snapshot(&db, "f-old-review")?,
            old_review
        );
        db.execute(
            "UPDATE games SET played_on=replace(?1,'-','.') WHERE id='f-old-review'",
            [&key],
        )?;
        let corrected = crate::games::archived_source_day(&db, "f-old-review")?;
        catalog::publish_game_puzzle_day(&db, "f-old-review", corrected)?;
        assert!(counts(&db, now)?.unwrap()["preparing"].as_bool().unwrap());
        prepare_test_day(&mut db, now)?;
        verify_counts(&db, 0, 1)?;
        assert_eq!(
            crate::db::learning_snapshot(&db, "f-old-review")?,
            old_review
        );
        let restored = review::next_at(&mut db, next(None), now)?.unwrap();
        assert_eq!(
            crate::study_store::test_attempt_card(&db, restored.attempt)?,
            "f-old-review"
        );
        Ok(())
    }

    #[test]
    fn schema_68_personal_tactics_are_due_with_zero_new_allowance() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("retained-immediate.sqlite3");
        let db = Database::predecessor(&path, 68)?;
        let now = Utc::now().timestamp();
        crate::games::test_puzzle_game(&db, "game", Some(&day_at(now)?))?;
        db.execute("UPDATE new_opening_settings SET tactic_limit=0", [])?;
        for card in ["captured", "game", "learned", "ordinary"] {
            tactic(&db, card, (card == "learned").then_some(now + 86_400))?;
        }
        db.execute(
            "UPDATE cards SET tactic_captured=1 WHERE id IN ('captured','learned')",
            [],
        )?;
        db.execute(
            "UPDATE cards SET source_game_id='game',source_ply=0 WHERE id='game'",
            [],
        )?;
        drop(db);

        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let status = counts(&db, now)?.unwrap();
        assert_eq!(status["new"], 0);
        // Schema107 already admits reviewed captures for ready confirmation,
        // separately from the two unseen personal introductions.
        assert_eq!(status["reviews"], 1);
        assert_eq!(status["immediate"], 2);
        let mut next = open_study(&mut db)?;
        let mut selected = Vec::new();
        while let Some(issued) = next {
            selected.push(crate::study_store::test_attempt_card(&db, issued.attempt)?);
            next = answer_and_next(&mut db, issued, "e2e4")?;
        }
        assert_eq!(selected, ["learned", "captured", "game"]);
        assert_eq!(
            charged(&db, &day(&db, &day_at(now)?)?.unwrap(), "tactic")?,
            0
        );
        assert!(crate::db::prior_review(&db, "ordinary")?.is_none());
        let after = counts(&db, now)?.unwrap();
        assert_eq!(after["immediate"], 1);
        assert_eq!(after["captured"], 1);
        assert!(crate::capture_recall::waiting(&db, "captured")?);
        assert!(crate::db::prior_review(&db, "captured")?.is_none());
        Ok(())
    }

    #[test]
    fn predecessor_queue_seed_fixture_requires_the_real_pause_schema_afterward() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("predecessor-pause.sqlite3");
        let mut db = Database::predecessor(&path, 103)?;
        let missing = tactics_paused(&db).expect_err("a predecessor has no tactic pause flag");
        assert!(missing.to_string().contains("no such column: tactics_paused"));
        let rejected: Result<()> = with_predecessor_queue_preferences(&mut db, |db| {
            assert!(!tactics_paused(db)?);
            anyhow::bail!("controlled predecessor seed failure");
        });
        assert_eq!(
            rejected.expect_err("the seed failure must be kept").to_string(),
            "controlled predecessor seed failure"
        );
        assert!(tactics_paused(&db).is_err(), "fixture view must be dropped on error");
        drop(db);

        Database::migrate_games(&path)?;
        let db = Database::init(&path)?;
        assert!(!tactics_paused(&db)?);
        db.execute("UPDATE new_opening_settings SET tactics_paused=1", [])?;
        assert!(tactics_paused(&db)?);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tactics_pause_fences_prepared_next_and_preserves_reviews_and_the_daily_target() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("tactics-pause.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let initial = queue_store::new_opening_settings(&db)?;
        let update = |saved: &crate::queue::NewOpeningSettings, tactics_paused| {
            crate::queue::UpdateNewOpeningSettings {
                dataset: saved.dataset.clone(), revision: saved.revision, paused: false,
                tactics_paused: Some(tactics_paused), ordering: crate::queue::NewOpeningOrder::Standard,
                opening_limit: Some(30), tactic_limit: Some(31),
            }
        };
        let saved = queue_store::save_new_opening_settings(&db, update(&initial, false))?;
        tactic(&db, "due-tactic", Some(now - 1))?;
        for index in 0..35 {
            tactic(&db, &format!("new-tactic-{index:02}"), None)?;
        }
        let mut repertoire = None;
        for reply in ["b7b6", "b7b5", "c7c6", "c7c5", "d7d6", "d7d5", "e7e6", "e7e5",
                      "f7f5", "g7g6", "g7g5", "g8f6", "b8c6", "h7h5", "h7h6"] {
            let route = chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: ["e2e4", reply, "g1f3", "a7a6", "d2d4"].map(str::to_owned).into(),
            };
            let line = catalog::save_opening(&db, &catalog::OpeningInput {
                name: format!("Branch after {reply}"), color: "white".into(), start_at: 0, route,
            }, repertoire.as_deref())?;
            if repertoire.is_none() {
                repertoire = Some(db.query_row(
                    "SELECT repertoire_id FROM openings WHERE id=?1", [&line], |row| row.get::<_, String>(0),
                )?);
            }
        }
        while !queue_store::seed_batch(&mut db)? {}
        let writer = Writer::start(db, None)?;
        let guard = WorkerSqlGuard::default();
        let mut pass = None;
        for lane in [Lane::Day, Lane::Due, Lane::Tactics, Lane::Openings, Lane::Order] {
            guarded_worker_turn(&path, &writer, now, lane, &mut pass, &guard).await?;
        }
        assert_worker_guard(&guard);
        let read = Database::read(&path)?;
        let planned = day(&read, &key)?.context("Missing frozen day")?;
        assert_eq!((planned.opening_limit, planned.tactic_limit), (30, 31));
        assert_ne!(planned.opening_head, 0, "large opening lane must publish through staging");
        assert_ne!(planned.tactic_head, 0, "large tactic lane must publish through staging");
        assert_eq!(lane_size(&read, &planned, "opening")?.0, 30);
        assert_eq!(lane_size(&read, &planned, "tactic")?.0, 31);
        let before = counts(&read, now)?.unwrap();
        assert_eq!(before["new"], 61);
        assert_eq!(before["reviews"], 1);
        assert!(order::published_order(&read, &key)?.is_some());
        let pause = update(&saved, true);
        let resume_without_fence = update(&saved, false);
        let key_for_probe = key.clone();
        let saved = writer.foreground(move |db| {
            let tx = db.transaction()?;
            let trigger: String = tx.query_row(
                "SELECT sql FROM sqlite_schema WHERE name='study_order_pause'", [], |row| row.get(0),
            )?;
            // Reintroduce the old opening-only invalidation. The prepared order
            // must remain stale and selectable under this negative control.
            tx.execute_batch("DROP TRIGGER study_order_pause")?;
            let old_trigger = trigger.replace("paused, tactics_paused", "paused")
                .replace(" OR new.tactics_paused<>old.tactics_paused", "");
            tx.execute_batch(&old_trigger)?;
            let paused = queue_store::save_new_opening_settings(&tx, pause)?;
            assert!(order::published_order(&tx, &key_for_probe)?.is_some());
            let mut resume = resume_without_fence;
            resume.revision = paused.revision;
            let saved = queue_store::save_new_opening_settings(&tx, resume)?;
            tx.execute_batch("DROP TRIGGER study_order_pause")?;
            tx.execute_batch(&trigger)?;
            tx.commit()?;
            Ok(saved)
        }).await?;
        let pause = update(&saved, true);
        let paused = writer.foreground(move |db| queue_store::save_new_opening_settings(db, pause)).await?;
        assert_eq!(paused.tactic_limit, 31);
        assert!(order::published_order(&read, &key)?.is_none());
        let paused_counts = counts(&read, now)?.unwrap();
        assert_eq!(paused_counts["new"], 30);
        assert_eq!(paused_counts["reviews"], 1);
        let dataset = paused.dataset.clone();
        let request = "ad000000000000000000000000000003";
        let key_for_request = key.clone();
        writer.foreground(move |db| {
            let command = serde_json::from_value(json!({
                "dataset":dataset, "day":key_for_request, "request":request, "kind":"tactic", "quantity":1
            }))?;
            assert!(matches!(add_new::submit(db, command, now)?, add_new::Reply::Pending));
            Ok(())
        }).await?;
        guarded_worker_turn(&path, &writer, now, Lane::TacticAddNew, &mut pass, &guard).await?;
        assert!(matches!(add_new::status(&read, request, &paused.dataset)?, add_new::Reply::Paused));
        guarded_worker_turn(&path, &writer, now, Lane::Order, &mut pass, &guard).await?;
        let due_only = read.query_row(
            "SELECT group_concat(card,',') FROM study_order_entry WHERE kind='tactic'
             AND generation=(SELECT head FROM study_order_state)", [],
            |row| row.get::<_, String>(0),
        )?;
        assert_eq!(due_only, "due-tactic");
        let active = writer.foreground(|db| {
            Ok(open_study(db)?.context("Paused tactics hid Study work")?.attempt)
        }).await?;
        let resume = update(&paused, false);
        writer.foreground(move |db| queue_store::save_new_opening_settings(db, resume)).await?;
        guarded_worker_turn(&path, &writer, now, Lane::Order, &mut pass, &guard).await?;
        writer.foreground(move |db| {
            assert_eq!(open_study(db)?.context("Active attempt was lost on resume")?.attempt, active);
            Ok(())
        }).await?;
        assert!(counts(&read, now)?.unwrap()["new"].as_u64().unwrap() >= 31);
        let resumed = day(&read, &key)?.unwrap();
        assert_eq!(resumed.tactic_head, planned.tactic_head);
        assert_eq!(lane_size(&read, &resumed, "tactic")?.0, 31);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_tactic_target_and_add_new_publish_complete_staged_lanes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("tactic-pages.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let saved = queue_store::new_opening_settings(&db)?;
        let dataset = saved.dataset.clone();
        queue_store::save_new_opening_settings(&db, crate::queue::UpdateNewOpeningSettings {
            dataset: saved.dataset, revision: saved.revision, paused: false, tactics_paused: Some(false),
            ordering: crate::queue::NewOpeningOrder::Standard, opening_limit: Some(0),
            tactic_limit: Some(130),
        })?;
        tactic(&db, "due-tactic", Some(now - 30))?;
        let label = |index| format!("new-tactic-{index:03}-{}", "a".repeat(96));
        for index in 0..133 {
            tactic(&db, &label(index), None)?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        let writer = Writer::start(db, None)?;
        let guard = WorkerSqlGuard::default();
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let worker = tokio::task::spawn_blocking({
            let path = path.clone();
            let writer = writer.clone();
            let guard = guard.clone();
            move || {
                SCHEDULER_SQL_GUARD.with(|current| current.replace(Some(guard)));
                // The addresses exceed this budget in aggregate, but every
                // bounded read can stage a fresh prefix of the exact plan.
                TACTIC_CAPTURE_TEST_BYTES.set(Some(8 * 1024));
                let result = run(&path, writer, shutdown);
                TACTIC_CAPTURE_TEST_BYTES.set(None);
                SCHEDULER_SQL_GUARD.with(|current| current.replace(None));
                result
            }
        });
        let verified = async {
            let read = Database::read(&path)?;
            let plan = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if let Some(plan) = day(&read, &key)?
                        && plan.tactic_head != 0
                        && order::published_order(&read, &key)?.is_some()
                    {
                        break Ok::<Day, anyhow::Error>(plan);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("Bounded tactic capture never published the daily lane")??;
            assert_eq!(lane_size(&read, &plan, "tactic")?, (130, 130));
            let status = counts(&read, now)?.context("Missing Study counts")?;
            assert_eq!(status["new"], 130);
            assert_eq!(status["reviews"], 1);
            let mut ordered = read.prepare(
                "SELECT card_id FROM daily_new WHERE day=?1 AND generation=?2 AND kind='tactic'
                 ORDER BY ordinal",
            )?;
            let cards = ordered.query_map((&key, plan.tactic_head), |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(cards, (0..130).map(label).collect::<Vec<_>>());
            let request = "ad000000000000000000000000000007";
            let submit_dataset = dataset.clone();
            let submit_day = key.clone();
            writer.foreground(move |db| {
                let command = serde_json::from_value(json!({
                    "request":request, "day":submit_day, "dataset":submit_dataset,
                    "kind":"tactic", "quantity":2
                }))?;
                assert!(matches!(add_new::submit(db, command, now)?, add_new::Reply::Pending));
                Ok(())
            }).await?;
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    match add_new::status(&read, request, &dataset)? {
                        add_new::Reply::Pending => tokio::time::sleep(Duration::from_millis(10)).await,
                        add_new::Reply::Added { added } => break Ok::<usize, anyhow::Error>(added),
                        _ => anyhow::bail!("Tactic addition failed"),
                    }
                }
            }).await.context("Bounded tactic capture never settled Add New")??;
            let expanded = day(&read, &key)?.context("Missing updated Study day")?;
            assert_ne!(plan.tactic_head, expanded.tactic_head);
            assert_eq!(expanded.tactic_limit, 132);
            assert_eq!(lane_size(&read, &expanded, "tactic")?, (132, 132));
            let replay_day = key.clone();
            writer.foreground(move |db| {
                let command = serde_json::from_value(json!({
                    "request":request, "day":replay_day, "dataset":dataset,
                    "kind":"tactic", "quantity":2
                }))?;
                assert!(matches!(add_new::submit(db, command, now)?, add_new::Reply::Added { added: 2 }));
                Ok(())
            }).await?;
            assert_eq!(day(&read, &key)?.unwrap().tactic_head, expanded.tactic_head);
            assert_eq!(counts(&read, now)?.unwrap()["reviews"], 1);
            tokio::time::timeout(Duration::from_secs(4), async {
                while order::published_order(&read, &key)?.is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok::<(), anyhow::Error>(())
            }).await.context("Missing combined Study order after Add New")??;
            let first = label(0);
            writer.foreground(move |db| {
                open_study(db)?.context("Missing issue from the combined order")?;
                let card: String = db.query_row("SELECT card_id FROM queue_issued", [], |row| row.get(0))?;
                assert!(card == "due-tactic" || card == first);
                Ok(())
            }).await?;
            Ok::<(), anyhow::Error>(())
        }.await;
        stop.send(true)?;
        worker.await??;
        assert_worker_guard(&guard);
        verified
    }

    #[test]
    fn pause_and_opening_prerequisites_leave_other_daily_work_available() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("paused.sqlite3"))?;
        let now = Utc::now().timestamp();
        opening(&db, "Opening chain", &["e2e4", "e7e5", "g1f3"])?;
        tactic(&db, "due", Some(now - 1))?;
        tactic(&db, "new", None)?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let key = day_at(now)?;
        db.execute("UPDATE new_opening_settings SET paused=1", [])?;
        let mut next = open_study(&mut db)?;
        let mut tactics = HashSet::new();
        while let Some(issued) = next {
            assert_eq!(issued.kind, "tactic");
            tactics.insert(crate::study_store::unanswered_card(&db)?.unwrap());
            next = answer_and_next(&mut db, issued, "e2e4")?;
        }
        assert_eq!(tactics, HashSet::from(["due".to_owned(), "new".to_owned()]));
        db.execute("UPDATE new_opening_settings SET paused=0", [])?;
        let parent = open_study(&mut db)?.unwrap();
        assert_eq!(parent.kind, "opening");
        assert_eq!(
            db.query_row(
                "SELECT waiting FROM daily_new WHERE day=?1 AND kind='opening' AND committed=0",
                [&key],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        assert_eq!(open_study(&mut db)?.unwrap().attempt, parent.attempt);
        let child = answer_and_next(&mut db, parent, "e2e4")?.unwrap();
        assert_eq!(child.kind, "opening");
        assert!(answer_and_next(&mut db, child, "g1f3")?.is_none());
        Ok(())
    }

    #[test]
    fn first_learning_during_or_after_publication_removes_fresh_membership() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("first-learning.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        for card in ["a", "b", "c"] {
            tactic(&db, card, None)?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        let current_day = day(&db, &key)?.unwrap();
        let draft = tactic_draft(&db, &current_day, clock(&db)?.tactics)?;
        let remaining = |db: &Connection| -> Result<Vec<String>> {
            Ok(db
                .prepare("SELECT card_id FROM daily_new ORDER BY ordinal")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        };
        db.execute("INSERT INTO learning VALUES('a',1,1,?1,?1)", [now + 600])?;
        assert_eq!(remaining(&db)?, ["b", "c"]);
        activate_new(&mut db, &current_day, &draft)?;
        assert_eq!(remaining(&db)?, ["b", "c"]);
        db.execute("INSERT INTO learning VALUES('b',1,1,?1,?1)", [now + 600])?;
        assert_eq!(remaining(&db)?, ["c"]);
        let next = open_study(&mut db)?.unwrap();
        assert_eq!(
            crate::study_store::test_attempt_card(&db, next.attempt)?,
            "c"
        );
        assert!(answer_and_next(&mut db, next, "e2e4")?.is_none());
        assert_eq!(charged(&db, &current_day, "tactic")?, 1);
        Ok(())
    }

    #[test]
    fn study_next_does_constant_sql_work_as_the_due_cohort_grows() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        let root = tempfile::tempdir()?;
        let now = Utc::now().timestamp();
        let mut steps = Vec::new();
        for size in [100, 10_000] {
            let mut db = Database::init(&root.path().join(format!("work-{size}.sqlite3")))?;
            db.execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
                 INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 SELECT printf('card%05d',i),'tactic','Due','white',?2,printf('card%05d',i),'[\"e2e4\"]'
                 FROM n",
                (size, chess::fen(&chess::position("")?)),
            )?;
            db.execute(
                "INSERT INTO learning SELECT id,1,1,?1,?1 FROM cards",
                [now - 1],
            )?;
            tactic(&db, "new", None)?;
            while !queue_store::seed_batch(&mut db)? {}
            prepare_test_day(&mut db, now)?;
            let count = Arc::new(AtomicUsize::new(0));
            let measured = Arc::clone(&count);
            db.progress_handler(
                1,
                Some(move || {
                    measured.fetch_add(1, Relaxed);
                    false
                }),
            );
            let issued = open_study(&mut db);
            db.progress_handler(0, None::<fn() -> bool>);
            assert!(
                crate::study_store::test_attempt_card(&db, issued?.unwrap().attempt)?
                    .starts_with("card")
            );
            steps.push(count.load(Relaxed));
        }
        assert!(steps[1] <= steps[0] + 64, "{steps:?}");
        Ok(())
    }

    #[test]
    fn due_cutoff_and_exact_revision_survive_rebuild() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("cutoff.sqlite3"))?;
        let now = 1_751_999_400;
        tactic(&db, "due", Some(now))?;
        tactic(&db, "due-later", Some(now + 60))?;
        tactic(&db, "superseded", Some(now))?;
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        // Even identical timestamps represent a new schedule obligation.
        db.execute(
            "UPDATE learning SET last_at=last_at,due_at=due_at WHERE card_id='superseded'",
            [],
        )?;
        tactic(&db, "newly-active", Some(now - 60))?;
        prepare_test_day(&mut db, now + 120)?;
        assert_eq!(peek(&db, now + 120)?.unwrap().0, "due");
        commit_slot(&db, "due", now + 120)?;
        assert!(peek(&db, now + 120)?.is_none());
        prepare_test_day(&mut db, now + 86_400)?;
        assert_eq!(peek(&db, now + 86_400)?.unwrap().0, "newly-active");
        Ok(())
    }

    #[test]
    fn encounter_capture_bounds_schema_resolution_by_original_deadline_and_stop() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("setup.sqlite3");
        Database::init(&path)?;
        let end = Instant::now() + Duration::from_millis(100);
        db::FIRST_SETUP_STEP.set(Some(Box::new(move || {
            std::thread::sleep(end.saturating_duration_since(Instant::now()));
        })));
        assert!(capture_before(&path, end, None).is_err());
        assert!(db::FIRST_SETUP_STEP.take().is_none());

        let (cancel, stop) = tokio::sync::watch::channel(false);
        db::FIRST_SETUP_STEP.set(Some(Box::new(move || {
            cancel.send_replace(true);
        })));
        assert!(capture_before(&path, Instant::now() + READ_BUDGET, Some(&stop)).is_err());
        assert!(*stop.borrow());
        capture_before(&path, Instant::now() + READ_BUDGET, None)?;
        Ok(())
    }

    #[tokio::test]
    async fn encounter_writer_does_not_wait_on_sqlite_or_commit_late() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("busy.sqlite3");
        let db = Database::init(&path)?;
        db.busy_timeout(Duration::from_secs(2))?;
        let writer = Writer::start(db, None)?;
        tokio::task::spawn_blocking(move || {
            let mut lock = Connection::open(&path)?;
            let held = lock.transaction_with_behavior(Immediate)?;
            let start = Instant::now();
            let blocked = forecast::write(&writer, start + Duration::from_millis(400), None, |db| {
                db.transaction_with_behavior(Immediate)?.commit()?;
                Ok(())
            });
            assert!(blocked.unwrap_err().is::<crate::writer::Unavailable>());
            assert!(start.elapsed() < Duration::from_secs(1));
            held.rollback()?;
            let end = Instant::now() + Duration::from_millis(100);
            let late = forecast::write(&writer, end, None, move |db| {
                let tx = db.transaction_with_behavior(Immediate)?;
                tx.execute("INSERT INTO daily_encounter_head VALUES('late',1,1)", [])?;
                std::thread::sleep(end.saturating_duration_since(Instant::now()));
                tx.commit()?;
                Ok(())
            });
            assert!(late.is_err());
            assert_eq!(lock.query_row("SELECT count(*) FROM daily_encounter_head", [], |r| r.get::<_,i64>(0))?, 0);
            writer.forecast(Instant::now()+Duration::from_secs(1), None, |db| {
                assert_eq!(db.pragma_query_value(None, "busy_timeout", |r| r.get::<_,u64>(0))?, 2000);
                db.execute("INSERT INTO daily_encounter_head VALUES('ready',2,2)", [])?;
                Ok(())
            })
        }).await?
    }

    #[tokio::test]
    async fn encounter_publication_survives_late_maia() -> Result<()> {
        for personal_first in [true, false] {
            encounter_delivery_order(personal_first).await?;
        }
        Ok(())
    }

    async fn encounter_delivery_order(personal_first: bool) -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("personal.sqlite3");
        let mut db = Database::init(&file)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=1,ordering='maia'", [])?;
        save_test_opening(&db, "white", "d2d4")?;
        let black = catalog::prepare_opening(&catalog::OpeningInput {
            name: "Caro-Kann".into(), color: "black".into(), start_at: 1,
            route: chess::Route { fen: chess::fen(&chess::position("")?),
                moves: vec!["e2e4".into(), "c7c6".into()] },
        })?;
        catalog::apply_opening(&db, &black, None, false)?;
        while !queue_store::seed_batch(&mut db)? {}
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let yesterday = key.parse::<NaiveDate>()?.pred_opt().unwrap().to_string();
        let wrong = crate::game_ir::Mainline::validate(&chess::Route {
            fen: String::new(), moves: vec!["e2e4".into(), "e7e5".into()],
        })?.encode();
        db.execute("INSERT INTO games(id,white,black,learner_color,game_ir,played_on,occurrence,outcome)
            VALUES ('personal','opponent','learner','black',?1,?2,'[null,null,null]','*')",
            (&wrong, yesterday))?;
        // Correct the date after staging on the first capture only. A stale
        // proposal must never publish its old score.
        db.execute_batch("CREATE TRIGGER correct_during_encounter AFTER INSERT ON daily_encounter
            WHEN NEW.score > 0.9 BEGIN
            UPDATE games SET played_on=date(played_on,'-14 days') WHERE id='personal'; END;")?;
        prepare_test_day(&mut db, now)?;
        let target: String = db.query_row("SELECT id FROM active_cards WHERE color='black'", [], |r| r.get(0))?;
        let writer = Writer::start(db, None)?;
        tokio::task::spawn_blocking(move || {
            let (_sender, stop) = tokio::sync::watch::channel(false);
            let end = Instant::now() + Duration::from_secs(10);
            let work = forecast::claim_today(&file, &writer, daily_forecast::PROFILE, end, None)?.unwrap();
            let read = Database::read(&file)?;
            if personal_first {
                assert!(encounters::refresh(&file, &writer, &stop, &key, end)?);
                assert_eq!(peek(&read, now)?.unwrap().0, target);
            }
            let result = Response {
                profile: work.request.profile, basis: work.request.basis, succeeded: true,
                scores: work.request.cards.into_iter().map(|id| {
                    let probability = if id == target { 0.01 } else { 0.99 };
                    (id, Score::Estimated { probability })
                }).collect(),
            };
            assert_eq!(forecast::submit(&file, &writer, work.ticket, result, now, None)?,
                daily_forecast::Delivery::Published);
            if !personal_first {
                assert_ne!(peek(&read, now)?.unwrap().0, target);
                assert!(encounters::refresh(&file, &writer, &stop, &key, end)?);
            }
            assert_eq!(peek(&read, now)?.unwrap().0, target);
            assert!(encounters::refresh(&file, &writer, &stop, &key, end)?);
            assert_eq!(read.query_row("SELECT count(*) FROM daily_encounter WHERE score BETWEEN 0.47 AND 0.48", [], |r| r.get::<_, i64>(0))?, 1);
            Ok::<_, anyhow::Error>(())
        }).await?
    }

    #[test]
    fn encounter_order_reaches_study_without_interactive_score_reads() -> Result<()> {
        for prefer_black in [true, false] {
            let root = tempfile::tempdir()?;
            let file = root.path().join("encounters.sqlite3");
            let mut db = Database::init(&file)?;
            db.execute("UPDATE new_opening_settings SET opening_limit=1,ordering='maia'", [])?;
            save_test_opening(&db, "white", "d2d4")?;
            let black = catalog::prepare_opening(&catalog::OpeningInput {
                name: "Caro-Kann".into(),
                color: "black".into(),
                start_at: 1,
                route: chess::Route {
                    fen: chess::fen(&chess::position("")?),
                    moves: vec!["e2e4".into(), "c7c6".into()],
                },
            })?;
            catalog::apply_opening(&db, &black, None, false)?;
            while !queue_store::seed_batch(&mut db)? {}
            let now = Utc::now().timestamp();
            let key = day_at(now)?;
            open_day(&mut db, &key, now)?;
            let desired = if prefer_black { "black" } else { "white" };
            let expected: String = db.query_row(
                "SELECT id FROM active_cards WHERE color=?1", [desired], |r| r.get(0),
            )?;
            // The published base order deliberately prefers the other colour.
            db.execute(
                "INSERT INTO daily_opening_order(day,card_id,ordinal)
                 SELECT ?1,id,color=?2 FROM active_cards", (&key, desired),
            )?;
            db.execute("UPDATE daily_clock SET last_order_day=?1", [&key])?;
            db.execute("UPDATE daily_day SET order_profile=?1", [daily_forecast::PROFILE])?;
            db.execute(
                "INSERT INTO daily_encounter(day,position,score)
                 SELECT ?1,position_id,1.0+(color=?2) FROM active_cards", (&key, desired),
            )?;
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|event: AuthContext<'_>| match event.action {
                AuthAction::Read { table_name: "cards", column_name: "position_id", .. }
                    if event.accessor.is_none() => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            let capture = |db: &Connection| -> Result<usize> {
                let today = day(db, &key)?.unwrap();
                let clock = clock(db)?;
                let (input, bytes) = daily_plan::complete_inline(capture_opening_input(
                    db, &today, &clock, true, async || false,
                ))?;
                assert_eq!(input.saved_order.len(), 2);
                Ok(bytes)
            };
            let unscored = capture(&db)?;
            // A partial generation is invisible.
            prepare_test_day(&mut db, now)?;
            assert_ne!(peek(&db, now)?.unwrap().0, expected);
            db.execute(
                "INSERT INTO daily_encounter_head(day,authoring,revision)
                 SELECT ?1,authoring,1 FROM daily_clock", [&key],
            )?;
            assert_eq!(capture(&db)?, unscored + 2 * encounter_bytes(&expected));
            let today = day(&db, &key)?.unwrap();
            let (mut rows, _) = daily_plan::complete_inline(capture_opening_input(
                &db, &today, &clock(&db)?, true, async || false,
            ))?;
            rows.encounters.clear();
            let mut bytes = CAPTURE_BYTES - encounter_bytes(&expected);
            daily_plan::complete_inline(rows.capture_scores(&db, &today, &mut bytes, &async || false))?;
            assert!(rows.encounters.is_empty());
            assert_eq!(bytes, CAPTURE_BYTES - encounter_bytes(&expected));
            assert_eq!(rows.saved_order.len(), 2);
            prepare_test_day(&mut db, now)?;
            drop(db);
            let mut db = Database::init(&file)?;
            db.flush_prepared_statement_cache();
            db.authorizer(Some(|event: AuthContext<'_>| match event.action {
                AuthAction::Read { table_name: "daily_encounter" | "daily_encounter_head" | "games", .. } =>
                    Authorization::Deny,
                _ => Authorization::Allow,
            }));
            open_study(&mut db)?.context("No opening introduction")?;
            assert_eq!(crate::study_store::unanswered_card(&db)?, Some(expected));
        }
        Ok(())
    }

    #[test]
    fn forecast_flip_preserves_issued_budget_and_follows_saved_order_next_day() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("forecast.sqlite3");
        let mut db = Database::init(&path)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=1", [])?;
        let fen = chess::fen(&chess::position("")?);
        for (name, movement) in [("first", "e2e4"), ("second", "d2d4")] {
            let opening = catalog::prepare_opening(&catalog::OpeningInput {
                name: name.into(),
                color: "white".into(),
                start_at: 0,
                route: chess::Route {
                    fen: fen.clone(),
                    moves: vec![movement.into()],
                },
            })?;
            catalog::apply_opening(&db, &opening, None, false)?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        let now = 1_751_999_400;
        prepare_test_day(&mut db, now)?;
        let key = day_at(now)?;
        let original = day(&db, &key)?.unwrap();
        let clock_snapshot = clock(&db)?;
        let input = openings(&db, &original, &clock_snapshot)?;
        let first = peek(&db, now)?.unwrap().0;
        let other = input
            .authored
            .as_ref()
            .unwrap()
            .keys
            .iter()
            .find(|id| **id != first)
            .unwrap()
            .clone();
        let batch = Response {
            profile: daily_forecast::PROFILE.to_owned(),
            basis: input.authored.as_ref().unwrap().basis.clone(),
            succeeded: true,
            scores: [
                (first.clone(), Score::Estimated { probability: 0.3 }),
                (other.clone(), Score::Estimated { probability: 0.7 }),
            ]
            .into(),
        };
        let ordered = input.ordered(Some(&batch));
        let ranked = input.draft(clock_snapshot.openings, &ordered, "maia");
        stage_order(&mut db, &key, 0, &ordered)?;
        commit_slot(&db, &first, now)?;
        // A result prepared before the issued slot cannot replace it.
        let tx = db.transaction_with_behavior(Immediate)?;
        forecast::publish_fresh_order(&tx, &original, &ranked, 2)?;
        tx.commit()?;
        assert!(clock(&db)?.last_order.is_none());
        let latest = day(&db, &key)?.unwrap();
        let input = openings(&db, &latest, &clock_snapshot)?;
        let ranked = input.draft(clock_snapshot.openings, &ordered, "maia");
        let tx = db.transaction_with_behavior(Immediate)?;
        forecast::publish_fresh_order(&tx, &latest, &ranked, 2)?;
        tx.commit()?;
        assert!(peek(&db, now)?.is_none());
        let next_day = now + 86_400;
        prepare_test_day(&mut db, next_day)?;
        assert_eq!(peek(&db, next_day)?.unwrap().0, other);
        assert_eq!(clock(&db)?.last_order, Some(key));
        Ok(())
    }

    #[test]
    fn forecast_request_depends_only_on_current_authored_routes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("forecast-input.sqlite3"))?;
        let input = catalog::OpeningInput {
            name: "Forecast input".into(),
            color: "white".into(),
            start_at: 0,
            route: chess::Route {
                fen: chess::fen(&chess::position("")?),
                moves: vec!["e2e4".into()],
            },
        };
        catalog::save_opening(&db, &input, None)?;
        let now = 1_751_999_400;
        let key = day_at(now)?;
        open_day(&mut db, &key, now)?;
        let today = day(&db, &key)?.unwrap();
        let prior = serde_json::to_value(
            authored(&db, &today, &clock(&db)?, Projection::Forecast)?.request(),
        )?;
        db.execute("INSERT INTO learning SELECT id,1,1,1,2 FROM cards", [])?;
        db.execute("UPDATE openings SET name='Display title'", [])?;
        let after = serde_json::to_value(
            authored(&db, &today, &clock(&db)?, Projection::Forecast)?.request(),
        )?;
        assert_eq!(prior, after);
        Ok(())
    }

    #[test]
    fn coverage_reorders_only_frozen_due_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("coverage-due.sqlite3"))?;
        let now = 1_751_999_400;
        for (name, id, schedule) in [
            ("First", "a", Some(now - 1)),
            ("Second", "b", Some(now)),
            ("Later", "c", Some(now + 60)),
            ("New", "d", None),
        ] {
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id)
                VALUES (?1,'opening',?2,'white',?3,?1,'[\"e2e4\"]',?1)",
                (id, name, chess::fen(&chess::position("")?)),
            )?;
            if let Some(schedule) = schedule {
                db.execute("INSERT INTO learning VALUES(?1,1,1,?2,?2)", (id, schedule))?;
            }
        }
        while !queue_store::seed_batch(&mut db)? {}
        prepare_test_day(&mut db, now)?;
        assert_eq!(peek(&db, now)?.unwrap().0, "a");
        db.execute(
            "UPDATE prepared_queue SET scope_b='applied report',
          slot_b=CASE card_id WHEN 'c' THEN 0 WHEN 'b' THEN 1 WHEN 'a' THEN 2 ELSE 3 END",
            [],
        )?;
        db.execute("UPDATE forecast_order_state SET bank=1", [])?;
        prepare_test_day(&mut db, now + 90)?;
        assert_eq!(peek(&db, now + 90)?.unwrap().0, "b");
        commit_slot(&db, "b", now + 90)?;
        assert_eq!(peek(&db, now + 90)?.unwrap().0, "a");
        let staged: i64 =
            db.query_row("SELECT count(*) FROM daily_opening_order", [], |r| r.get(0))?;
        assert_eq!(staged, 0);
        Ok(())
    }
}
