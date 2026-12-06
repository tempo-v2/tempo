//! Persisted daily membership. The serving reader only sees prepared work.

pub(crate) mod add_new;
pub(crate) mod focus;
pub(crate) mod forecast;
pub(crate) mod opening_pass;
pub(crate) mod order;
mod priority;
use crate::{
    daily_forecast::{self, Request, Response, Score},
    daily_openings::{self, ForecastReply, OpeningProjectionExpired, Projection, Reply, SavedLine},
    daily_plan::{self, Candidate, Prerequisites, Selection},
    db::{self, Database},
    writer::Writer,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Days, Local, NaiveDate, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior::Immediate, params};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    time::{Duration, Instant},
};

const BATCH: usize = 64;
const ANSWER_UNLOCK_BATCH: usize = 12;
const WORKER_UNLOCK_BATCH: usize = 32;
const READ_BUDGET: Duration = Duration::from_secs(15);
const CAPTURE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
pub struct Preparing;
impl std::fmt::Display for Preparing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Preparing the Study queue. Retry Next.")
    }
}
impl std::error::Error for Preparing {}

pub(crate) fn day_at(now: i64) -> Result<String> {
    Ok(DateTime::from_timestamp(now, 0)
        .context("Invalid Study clock")?
        .with_timezone(&Local)
        .date_naive()
        .to_string())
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
        .query_row(
            "SELECT cutoff,high_water,daily_day.opening_limit+opening_extra,daily_day.tactic_limit+tactic_extra,
                mode,due_head,due_coverage,openings_version,tactics_version,opening_order,
                fresh_order,commitments,mix_balance,opening_new_head,tactic_new_head,paused,tactic_first_grades,
                intake_state<>'regular'
         FROM daily_day CROSS JOIN new_opening_settings WHERE day=?1",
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
    Ok(db.query_row(
        "SELECT openings,tactics,coverage,last_order_day,current_day,authoring,priority,sequence FROM daily_clock",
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
    let tactics = day.tactic_limit != 0 && tactic_ready;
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
        tactics_pending: day.tactic_limit != 0 && !tactic_ready,
        reviews,
        introductions: if openings { size("opening")? } else { 0 }
            + if tactics { size("tactic")? } else { 0 },
    })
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
            if today.opening_head == 0 {
                db.execute(
                    "UPDATE daily_new SET waiting=waiting-1
                     WHERE day=?1 AND generation=0 AND kind='opening' AND committed=0 AND waiting>0
                       AND EXISTS(SELECT 1 FROM json_each(parents) WHERE value=?2)",
                    (&day, card),
                )?;
            } else if today.openings_ready(&clock(db)?) {
                let generation = today.opening_head;
                if unlock_children(db, &day, generation, card, ANSWER_UNLOCK_BATCH)? {
                    db.execute(
                        "INSERT OR IGNORE INTO daily_new_unlock VALUES(?1,?2)",
                        (generation, card),
                    )?;
                }
            }
            db.execute(
                "UPDATE daily_day SET commitments=commitments+1 WHERE day=?1",
                [&day],
            )?;
        }
    }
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
    Ok(due_and_tactics_ready(day, clock)
        && (!openings_needed
            || day.openings_ready(clock) && pending_unlock(db, day.opening_head)?.is_none()))
}

fn due_and_tactics_ready(day: &Day, clock: &Clock) -> bool {
    day.due_head.is_some() && (day.tactic_limit == 0 || day.tactics == Some(clock.tactics))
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
    if !due_and_tactics_ready(&day, &clock) {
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
    let openings = day.openings_ready(&clock) && taking_new(db)?;
    let tactics = day.tactics == Some(clock.tactics);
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
        (&day.key, day.due_head),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (committed_new, committed_due, committed_immediate, incomplete_pending): (i64, u32, u32, bool) = db.query_row(
        "WITH pending AS MATERIALIZED (
           SELECT card_id FROM queue_pending ORDER BY available_after,accepted_at,card_id LIMIT 10001
         ), committed(card_id) AS (
           SELECT card_id FROM queue_issued UNION SELECT card_id FROM pending
         )
         SELECT coalesce(sum(p.due_at IS NULL AND p.tactic_source IS NULL),0),
           coalesce(sum(p.due_at IS NOT NULL),0),
           coalesce(sum(p.due_at IS NULL AND p.tactic_source IS NOT NULL),0),
           ((SELECT count(*) FROM pending)=10001 AND EXISTS(
              SELECT 1 FROM pending q CROSS JOIN study_card_holds h ON h.card=q.card_id
              WHERE h.until_day IS NULL OR h.until_day>?1))
         FROM committed c CROSS JOIN prepared_queue p ON p.card_id=c.card_id
         WHERE p.active=1 AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
           AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
           AND NOT EXISTS(SELECT 1 FROM daily_due d
             WHERE d.day=?1 AND d.generation=?2 AND d.card_id=c.card_id)",
        (&day.key, day.due_head),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let incomplete_due = due_window == 10001 && reviews != due_window;
    let immediate: u32 = db.query_row(
        "SELECT count(*) FROM (
           SELECT 1 FROM prepared_queue INDEXED BY prepared_immediate_tactic
           WHERE active=1 AND reserved=0 AND due_at IS NULL
             AND tactic_source='captured' AND tactic_hold_until IS NULL
           UNION ALL
           SELECT 1 FROM prepared_queue INDEXED BY prepared_immediate_game
           WHERE active=1 AND reserved=0 AND due_at IS NULL
             AND tactic_source='games' AND tactic_hold_until IS NULL
             AND game_played_day BETWEEN ?1 AND ?2 LIMIT 10001
         )",
        (game_puzzle_start(&day.key)?, &day.key),
        |row| row.get(0),
    )?;
    reviews += committed_due;
    new += committed_new;
    let cap = crate::queue::COUNT_CAP as u32;
    let capped = |count| {
        if count > cap {
            json!({"at_least":cap})
        } else {
            json!(count)
        }
    };
    let reviews = capped(reviews);
    let immediate = capped(immediate + committed_immediate);
    let order_ready = order::published_order(db, &day.key)?
        .is_some_and(|order| (order.remaining || order.complete) && !order.unavailable_openings);
    Ok(Some(
        json!({"day":day.key,"dataset":db::dataset(db)?,"new":new,"reviews":reviews,
        "immediate":immediate,"opening_order":day.source,"preparing":incomplete_due || incomplete_pending || !order_ready || !all_lanes_ready(db,&day,&clock)?}),
    ))
}

#[derive(Clone)]
struct Due {
    card: String,
    kind: String,
    schedule: i64,
    group: Option<String>,
    slot: Option<i64>,
}

fn due_rows(db: &Connection, day: &Day) -> Result<Vec<Due>> {
    let bank = crate::opening_rank::active_bank(db)?;
    let mut stmt = db.prepare(&format!(
        "SELECT p.card_id,p.kind,p.schedule_version,p.scope_{bank},p.slot_{bank}
        FROM prepared_queue p WHERE p.active=1 AND p.reserved=0 AND p.due_at<=?1
          AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
          AND p.schedule_version<=?2 AND p.availability_version<=?2
          AND (p.tactic_source IS NOT 'games' OR p.game_played_day BETWEEN ?4 AND ?3)
          AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?3))
          AND NOT EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id)
        ORDER BY p.due_at,p.card_id"
    ))?;
    let rows = stmt.query_map(
        (
            day.cutoff,
            day.high_water,
            &day.key,
            game_puzzle_start(&day.key)?,
        ),
        |r| {
            Ok(Due {
                card: r.get(0)?,
                kind: r.get(1)?,
                schedule: r.get(2)?,
                group: r.get(3)?,
                slot: r.get(4)?,
            })
        },
    )?;
    let mut items = Vec::new();
    let mut bytes = 0;
    for row in rows {
        let row = row?;
        bytes += row.card.len()
            + row.kind.len()
            + row.group.as_ref().map_or(0, String::len)
            + std::mem::size_of::<Due>();
        ensure!(
            bytes <= CAPTURE_BYTES,
            "Daily due snapshot exceeds its byte budget"
        );
        items.push(row);
    }
    // The earliest outstanding due opening activates its Coverage group. Within it,
    // the report's saved slot wins. The tactic stream keeps chronological order.
    let mut groups: HashMap<String, BTreeMap<(i64, usize), usize>> = HashMap::new();
    for (index, due) in items.iter().enumerate() {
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

fn stage_due(
    db: &mut Connection,
    day: &Day,
    generation: i64,
    start: usize,
    rows: &[Due],
) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO daily_due
        SELECT ?1,?2,p.card_id,p.kind,?3,p.schedule_version FROM prepared_queue p
        WHERE p.card_id=?4 AND p.active=1 AND p.reserved=0 AND p.schedule_version=?5
          AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
          AND p.availability_version<=?6
          AND (p.tactic_source IS NOT 'games' OR p.game_played_day BETWEEN ?7 AND ?1)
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
    drop(insert);
    tx.commit()?;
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

fn tactic_draft(db: &Connection, day: &Day, version: i64) -> Result<Draft> {
    let limit = day.tactic_limit.saturating_sub(charged(db, day, "tactic")?);
    let mut query = db.prepare(
        "SELECT p.card_id,p.availability_version
         FROM prepared_queue p INDEXED BY prepared_ordinary_tactic
         WHERE p.kind='tactic' AND p.active=1 AND p.reserved=0 AND p.due_at IS NULL
           AND p.tactic_source IS NULL AND p.availability_version<=?1 AND p.schedule_version<=?1
           AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?2))
           AND NOT EXISTS(SELECT 1 FROM daily_new n WHERE n.day=?2 AND n.generation=0 AND n.card_id=p.card_id AND n.committed=1)
         ORDER BY p.card_id LIMIT ?3",
    )?;
    let mut rows = Vec::new();
    let mut bytes = 0;
    for row in query.query_map(params![day.high_water, day.key, limit], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })? {
        let (card, availability) = row?;
        bytes += card.len() + size_of::<(Candidate, i64)>();
        ensure!(
            bytes <= CAPTURE_BYTES,
            "Daily tactics exceed their capture budget"
        );
        rows.push((
            Candidate {
                card,
                prerequisites: daily_plan::Prerequisites::NoneRequired,
            },
            availability,
        ));
    }
    let (candidates, versions): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
    let selected = daily_plan::pick(&candidates, &HashSet::new(), &HashSet::new(), limit)
        .into_iter()
        .zip(versions)
        .collect();
    Ok(Draft {
        selected,
        kind: "tactic",
        version,
        priority: 0,
        staged: None,
        source: "standard",
    })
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
    let mut stmt = db.prepare(&format!(
        "SELECT a.id,a.repertoire_id,a.color,a.start_at,octet_length(a.route)
         FROM active_opening_routes a{route_filter} ORDER BY a.id",
    ))?;
    let mut load_route = db.prepare_cached(
        "SELECT CASE WHEN octet_length(route)<=?2 THEN route END
         FROM active_opening_routes WHERE id=?1",
    )?;
    let mut rows = match scope {
        Some(scope) => stmt.query((&scope.repertoire, &scope.color))?,
        None => stmt.query([])?,
    };
    while let Some(r) = rows.next()? {
        let route_bytes: usize = r.get::<_, Option<_>>(4)?.ok_or(Preparing)?;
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
         WHERE (c.repertoire_id,c.color)=(?1,?2) AND payload.retired=0 ORDER BY c.id"
            .to_owned()
    } else {
        format!(
            "SELECT id,repertoire_id,position_id,octet_length(answers),{metadata_columns}
             FROM active_cards WHERE kind='opening' ORDER BY id"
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
    while let Some(r) = rows.next()? {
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
        })
    }
}

#[cfg(test)]
fn openings(db: &Connection, day: &Day, clock: &Clock) -> Result<Openings> {
    opening_rows(db, day, clock)?.compile(|| false)
}

fn opening_rows(db: &Connection, day: &Day, clock: &Clock) -> Result<Openings<AuthoredRows>> {
    let mut focus = focus::scope(db, &day.key)?
        .map(|scope| {
            let cards = scope.cards(db)?;
            Ok::<_, anyhow::Error>((scope, cards))
        })
        .transpose()?;
    let focused: HashSet<_> = focus
        .iter()
        .flat_map(|(_, cards)| {
            cards
                .iter()
                .filter(|entry| entry.teachable)
                .map(|entry| entry.card.as_str())
        })
        .collect();
    let authored = match &focus {
        Some((scope, _)) if scope.line.is_some() => None,
        _ => Some(authored_rows(
            db,
            day,
            clock,
            Projection::Prerequisites,
            focus.as_ref().map(|(scope, _)| scope),
        )?),
    };
    let priority = focus.is_none() && clock.priority != 0;
    let mut available = HashMap::new();
    let mut priority_available = HashMap::new();
    let mut lifecycles = HashMap::new();
    let mut schedule_held = HashSet::new();
    let mut bytes = authored.as_ref().map_or(0, |rows| rows.bytes);
    let mut introduced = HashSet::new();
    let mut pinned = HashSet::new();
    // Queue leases and released targets protect pending introductions during replanning.
    let from = if focus.is_some() {
        "json_each(?2) member CROSS JOIN prepared_queue p ON p.card_id=member.value"
    } else {
        "prepared_queue p"
    };
    let mut stmt = db.prepare(&format!("SELECT p.card_id,p.availability_version,p.schedule_version,
            p.due_at IS NOT NULL,p.reserved,coalesce(n.committed,0),
            EXISTS(SELECT 1 FROM queue_issued q WHERE q.card_id=p.card_id AND q.availability=p.availability_version)
                OR EXISTS(SELECT 1 FROM queue_pending q WHERE q.card_id=p.card_id AND q.availability=p.availability_version),
            NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
        FROM {from} LEFT JOIN daily_new n ON n.day=?1 AND n.generation=0 AND n.card_id=p.card_id AND n.committed=1
        WHERE p.kind='opening' AND p.active=1
          AND EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id)"))?;
    let mut rows = if let Some((_, cards)) = &focus {
        let members =
            serde_json::to_string(&cards.iter().map(|entry| &entry.card).collect::<Vec<_>>())?;
        bytes += members.len()
            + cards
                .iter()
                .map(|entry| entry.card.len() + size_of::<focus::FocusCard>())
                .sum::<usize>();
        ensure!(bytes <= CAPTURE_BYTES, Preparing);
        stmt.query((&day.key, members))?
    } else {
        stmt.query([&day.key])?
    };
    while let Some(r) = rows.next()? {
        let card: String = r.get(0)?;
        let availability: i64 = r.get(1)?;
        let schedule: i64 = r.get(2)?;
        let learned: bool = r.get(3)?;
        let reserved: bool = r.get(4)?;
        let committed: bool = r.get(5)?;
        let active: bool = r.get(6)?;
        let eligible: bool = r.get(7)?;
        if focus.is_some() {
            bytes += 3 * (card.len() + size_of::<(String, i64)>());
            ensure!(bytes <= CAPTURE_BYTES, Preparing);
        }
        if learned {
            introduced.insert(card.clone());
        }
        if !learned && active {
            pinned.insert(card.clone());
        }
        if priority {
            bytes += 3 * (card.len() + size_of::<String>() + size_of::<i64>());
            ensure!(
                bytes <= CAPTURE_BYTES,
                "Daily opening priority snapshot exceeds its byte budget"
            );
            lifecycles.insert(card.clone(), availability);
            if !learned && schedule > day.high_water {
                schedule_held.insert(card.clone());
            }
        }
        if eligible && schedule <= day.high_water && !learned && !reserved && !committed && !active
        {
            if availability <= day.high_water || focused.contains(card.as_str()) {
                available.insert(card.clone(), availability);
            }
            if priority {
                priority_available.insert(card, availability);
            }
        }
    }
    let saved_order = match &mut focus {
        Some((scope, cards)) if scope.line.is_none() => {
            let order = saved_opening_order(db, day, clock, Some(scope), CAPTURE_BYTES - bytes)?;
            cards.sort_unstable_by(|a, b| {
                order
                    .get(&a.card)
                    .unwrap_or(&usize::MAX)
                    .cmp(order.get(&b.card).unwrap_or(&usize::MAX))
                    .then_with(|| a.card.cmp(&b.card))
            });
            order
        }
        Some(_) => HashMap::new(),
        None => saved_opening_order(db, day, clock, None, CAPTURE_BYTES)?,
    };
    let limit = day
        .opening_limit
        .saturating_sub(charged(db, day, "opening")?);
    Ok(Openings {
        authored,
        focus,
        available,
        priority_available,
        lifecycles,
        schedule_held,
        priority_generation: clock.priority,
        introduced,
        pinned,
        limit,
        saved_order,
    })
}

fn saved_opening_order(
    db: &Connection,
    day: &Day,
    clock: &Clock,
    scope: Option<&focus::Scope>,
    budget: usize,
) -> Result<HashMap<String, usize>> {
    let mut saved_order = HashMap::new();
    if day.mode == "maia"
        && let Some(previous) = &clock.last_order
    {
        let query = if scope.is_some() {
            "SELECT o.card_id,o.ordinal FROM daily_day d
             CROSS JOIN active_opening_position c
             CROSS JOIN daily_opening_order o ON (o.day,o.card_id)=(d.day,c.id)
             WHERE d.day=?1 AND d.order_profile=?2 AND (c.repertoire_id,c.color)=(?3,?4)"
        } else {
            "SELECT o.card_id,o.ordinal FROM daily_opening_order o
             JOIN daily_day d USING(day) WHERE o.day=?1 AND d.order_profile=?2"
        };
        let mut stmt = db.prepare(query)?;
        let mut rows = match scope {
            Some(scope) => stmt.query((
                previous,
                daily_forecast::PROFILE,
                &scope.repertoire,
                &scope.color,
            ))?,
            None => stmt.query((previous, daily_forecast::PROFILE))?,
        };
        let mut bytes = 0;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            bytes += key.len() + size_of::<(String, usize)>();
            ensure!(bytes <= budget, Preparing);
            saved_order.insert(key, row.get(1)?);
        }
    }
    Ok(saved_order)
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

    fn saved_order_until(&self, stopped: impl Fn() -> bool) -> Option<Vec<String>> {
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
            if stopped() {
                return None;
            }
            ordered.insert((
                self.saved_order.get(card).copied().unwrap_or(usize::MAX),
                card,
            ));
        }
        let mut cards = Vec::with_capacity(ordered.len());
        for (_, card) in ordered {
            if stopped() {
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
        let mut candidates = Vec::new();
        if let Some((scope, cards)) = &self.focus {
            let mut preceding = Vec::new();
            let members: HashSet<_> = cards.iter().map(|entry| &entry.card).collect();
            for entry in cards {
                let card = &entry.card;
                if expired() {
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
            for card in ordered {
                if expired() {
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
        let selected = daily_plan::pick_until(
            &candidates,
            &self.introduced,
            &self.pinned,
            self.limit,
            expired,
        )?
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
        match self {
            Self::Required(writer, stop) => writer.recovery_until(deadline, stop, apply),
            Self::Forecast(writer, stop) => writer.forecast(deadline, stop, apply),
        }
    }
}

fn allocate_stage(
    preparation: Preparation<'_>,
    day: &Day,
    kind: &'static str,
    deadline: Instant,
) -> Result<i64> {
    let day_key = day.key.clone();
    preparation.write(deadline, move |db| {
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
    })
}

fn stage_new(
    preparation: Preparation<'_>,
    day: &Day,
    draft: &mut Draft,
    deadline: Instant,
) -> Result<()> {
    let kind = draft.kind;
    let generation = allocate_stage(preparation, day, kind, deadline)?;
    // Each slot also updates its generation's count row.
    for (batch, rows) in draft.selected.chunks(BATCH).enumerate() {
        let rows = rows.to_vec();
        let day = day.key.clone();
        preparation.write(deadline, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            insert_slots(&tx, &day, kind, generation, batch * BATCH, &rows)?;
            tx.commit()?;
            Ok(())
        })?;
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
            preparation.write(deadline, move |db| {
                let tx = db.transaction_with_behavior(Immediate)?;
                let mut insert =
                    tx.prepare_cached("INSERT INTO daily_new_parent VALUES(?1,?2,?3)")?;
                for (parent, child) in &batch {
                    insert.execute((generation, parent, child))?;
                }
                drop(insert);
                tx.commit()?;
                Ok(())
            })?;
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
        && clock.current_day.as_ref() == Some(&day.key)
        && current.as_ref().is_some_and(|current| {
            current.commitments == day.commitments
                && current.head(draft.kind) == day.head(draft.kind)
                && if opening {
                    current.fresh == day.fresh && current.opening_paused == day.opening_paused
                } else {
                    current.tactic_first_grades == day.tactic_first_grades
                }
        })
        && (!opening || draft.priority == clock.priority))
}

fn publish_slots(tx: &Connection, day: &Day, draft: &Draft) -> Result<bool> {
    if !draft_current(tx, day, draft)? {
        return Ok(false);
    }
    let opening = draft.kind == "opening";
    let head = day.head(draft.kind);
    if let Some(generation) = draft.staged {
        let count = tx
            .query_row(
                "SELECT coalesce((SELECT total FROM daily_new_size
             WHERE day=s.day AND kind=s.kind AND generation=s.generation),0)
             FROM daily_new_stage s WHERE generation=?1 AND expires>?2",
                (generation, Utc::now().timestamp()),
                |row| row.get::<_, usize>(0),
            )
            .optional()?;
        if count != Some(draft.selected.len()) {
            return Ok(false);
        }
    }
    // Generation zero also holds charged cards. Retire its bounded
    // uncommitted rows before switching so later charges can occupy those keys.
    if draft.staged.is_none() || head == 0 {
        ensure!(
            lane_size(tx, day, draft.kind)?.0 <= 20,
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
            draft.selected.len() <= 20,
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

fn replace_with_staging_if_needed(
    preparation: Preparation<'_>,
    day: &Day,
    draft: &mut Draft,
    deadline: Instant,
) -> Result<()> {
    let regular_max = usize::from(crate::queue::MAX_DAILY_NEW);
    let limit = if draft.kind == "opening" {
        day.opening_limit
    } else {
        day.tactic_limit
    };
    if limit > regular_max || draft.kind == "opening" && day.opening_head != 0 {
        stage_new(preparation, day, draft, deadline)?;
    }
    Ok(())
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
    let db = Database::read_with_busy_timeout(path, Duration::ZERO)?;
    limit_capture(&db, deadline, stop);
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

fn prune(db: &Connection, day: &str) -> Result<()> {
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
    db.execute("DELETE FROM daily_day WHERE day IN (SELECT d.day FROM daily_day d WHERE day<date(?1,'-1 day')
       AND day IS NOT (SELECT last_order_day FROM daily_clock)
       AND NOT EXISTS(SELECT 1 FROM daily_new WHERE day=d.day)
       AND NOT EXISTS(SELECT 1 FROM daily_due WHERE day=d.day)
       AND NOT EXISTS(SELECT 1 FROM daily_opening_order WHERE day=d.day)
       AND NOT EXISTS(SELECT 1 FROM daily_new_size WHERE day=d.day)
       AND NOT EXISTS(SELECT 1 FROM daily_new_stage WHERE day=d.day) LIMIT 16)", [day])?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Lane {
    Day,
    Due,
    Tactics,
    Openings,
    AddNew,
    Order,
}

#[cfg(test)]
fn turn(
    path: &Path,
    writer: &Writer,
    now: i64,
    lane: Lane,
    priority: &mut Option<priority::Pass>,
) -> Result<bool> {
    let (_running, stop) = tokio::sync::watch::channel(false);
    turn_controlled(
        path,
        Preparation::Required(writer, &stop),
        now,
        lane,
        priority,
    )
}

fn turn_controlled(
    path: &Path,
    preparation: Preparation<'_>,
    now: i64,
    lane: Lane,
    priority: &mut Option<priority::Pass>,
) -> Result<bool> {
    let key = day_at(now)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let read_deadline = Instant::now() + READ_BUDGET;
    let read = capture_before(path, read_deadline, preparation.shutdown())?;
    if matches!(lane, Lane::AddNew) {
        return add_new::turn(&read, preparation, now);
    }
    if matches!(lane, Lane::Order) {
        return order::prepare(&read, preparation, &key, read_deadline, deadline);
    }
    let tx = read.unchecked_transaction()?;
    let clock = clock(&tx)?;
    if matches!(lane, Lane::Day) {
        if clock.current_day.as_ref() == Some(&key) {
            if !crate::queue_store::tactic_holds_need_release(&tx, &key)? {
                return Ok(false);
            }
            tx.commit()?;
            preparation.write(deadline, |db| {
                crate::queue_store::release_tactic_holds(db, &day_at(Utc::now().timestamp())?)
            })?;
            return Ok(true);
        }
        tx.commit()?;
        preparation.write(deadline, |db| {
            let admitted_at = Utc::now().timestamp();
            open_day(db, &day_at(admitted_at)?, admitted_at)
        })?;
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
        let rows = due_rows(&tx, &day)?;
        tx.commit()?;

        let reserve_day = key.clone();
        let Some(generation) =
            preparation.write(deadline, move |db| reserve_due_generation(db, &reserve_day))?
        else {
            return Ok(true);
        };
        for (batch, rows) in rows.chunks(BATCH).enumerate() {
            let draft = day.clone();
            let rows = rows.to_vec();
            preparation.write(deadline, move |db| {
                stage_due(db, &draft, generation, batch * BATCH, &rows)
            })?;
        }
        let Some(order) = order::StagedOrder::stage(
            path,
            preparation,
            &key,
            order::LaneReplacement::Due(generation),
            deadline,
        )?
        else {
            return Ok(true);
        };
        let coverage = clock.coverage;
        preparation.write(deadline, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            if day_at(Utc::now().timestamp())? != key
                || !order.current(&tx, &key)?
                || !tx.query_row(
                    "SELECT current_day=?1 AND coverage=?2 AND due_generation=?3 FROM daily_clock",
                    (&key, coverage, generation),
                    |row| row.get(0),
                )?
            {
                return Ok(());
            }
            activate_due(&tx, &key, generation, coverage)?;
            order.activate(&tx, &key)?;
            tx.commit()?;
            Ok(())
        })?;
        return Ok(true);
    }
    if matches!(lane, Lane::Tactics) && day.tactics != Some(clock.tactics) {
        let mut draft = tactic_draft(&tx, &day, clock.tactics)?;
        tx.commit()?;
        replace_with_staging_if_needed(preparation, &day, &mut draft, deadline)?;
        preparation.write(deadline, move |db| activate_new(db, &day, &draft))?;
        return Ok(true);
    }
    if matches!(lane, Lane::Openings)
        && day.openings_ready(&clock)
        && let Some(parent) = pending_unlock(&tx, day.opening_head)?
    {
        tx.commit()?;
        preparation.write(deadline, move |db| {
            drain_unlock(db, &day.key, day.opening_head, &parent)
        })?;
        return Ok(true);
    }
    if matches!(lane, Lane::Openings) && clock.priority != 0 && focus::scope(&tx, &key)?.is_none() {
        return priority::turn(&read, tx, preparation, day, clock, priority, read_deadline);
    }
    if matches!(lane, Lane::Openings) && !day.openings_ready(&clock) {
        let mut draft = if day.opening_limit > 0 || has_unseen_opening_commitment(&tx)? {
            let input =
                opening_rows(&tx, &day, &clock)?.compile(|| preparation.stopped(read_deadline))?;
            let source = input.source(&day);
            let stopped = || preparation.stopped(read_deadline);
            let order = input
                .saved_order_until(stopped)
                .context(OpeningProjectionExpired)?;
            input
                .draft_until(clock.openings, &order, source, &[], stopped)
                .context(OpeningProjectionExpired)?
        } else {
            Draft {
                selected: Vec::new(),
                kind: "opening",
                version: clock.openings,
                priority: clock.priority,
                staged: None,
                source: "standard",
            }
        };
        tx.commit()?;
        replace_with_staging_if_needed(preparation, &day, &mut draft, deadline)?;
        preparation.write(deadline, move |db| activate_new(db, &day, &draft))?;
        return Ok(true);
    }
    Ok(false)
}

fn reclaim_preparation(preparation: Preparation<'_>, day: String, now: i64) {
    let stage_day = day.clone();
    let observe = |outcome: Result<()>| {
        if let Err(error) = outcome
            && !error.is::<crate::writer::Unavailable>()
        {
            eprintln!("Daily Study cleanup will retry: {error:#}");
        }
    };
    let deadline = || Instant::now() + Duration::from_secs(2);
    observe(preparation.write(deadline(), move |db| prune(db, &day)));
    observe(preparation.write(deadline(), move |db| prune_new_stages(db, &stage_day, now)));
    observe(preparation.write(deadline(), |db| order::prune(db)));
}

fn finish_stopping_lane(lane: Lane, error: anyhow::Error) -> Result<()> {
    let interrupted = error
        .downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        == Some(rusqlite::ErrorCode::OperationInterrupted);
    if interrupted
        || error.is::<crate::writer::Unavailable>()
        || error.is::<OpeningProjectionExpired>()
        || error.is::<Preparing>()
    {
        Ok(())
    } else {
        Err(error).with_context(|| format!("Daily Study {lane:?} failed while stopping"))
    }
}

pub fn run(
    path: &Path,
    writer: Writer,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let mut last_cleanup = Instant::now();
    let preparation = Preparation::Required(&writer, &shutdown);
    let mut priority = None;
    let mut lanes = [
        Lane::Day,
        Lane::Due,
        Lane::Tactics,
        Lane::Openings,
        Lane::AddNew,
        Lane::Order,
    ]
    .map(|lane| (lane, Instant::now()));
    while !*shutdown.borrow() {
        let now = Utc::now().timestamp();
        let mut progressed = false;
        for (lane, retry) in &mut lanes {
            if *shutdown.borrow() {
                return Ok(());
            }
            if Instant::now() < *retry {
                continue;
            }
            match turn_controlled(path, preparation, now, *lane, &mut priority) {
                Ok(work) => progressed |= work,
                Err(error) if *shutdown.borrow() => return finish_stopping_lane(*lane, error),
                Err(error) => {
                    eprintln!("Daily Study {lane:?} preparation: {error:#}");
                    *retry = Instant::now() + Duration::from_secs(2);
                }
            }
        }
        if last_cleanup.elapsed() >= Duration::from_secs(15) {
            if let Ok(day) = day_at(now) {
                reclaim_preparation(preparation, day, now);
            }
            last_cleanup = Instant::now();
        }
        if !progressed {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    Ok(())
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

#[cfg(test)]
pub fn prepare_test_day(db: &mut Connection, now: i64) -> Result<()> {
    let key = day_at(now)?;
    open_day(db, &key, now)?;
    let day = day(db, &key)?.unwrap();
    let clock = clock(db)?;
    prepare_test_due(db, &day, &clock)?;
    let tactics = tactic_draft(db, &day, clock.tactics)?;
    activate_new(db, &day, &tactics)?;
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
        db.execute(
            "INSERT INTO learning
             SELECT id,5,3,?1,?2 FROM active_cards WHERE kind='opening'",
            (now - 86400, now - 60),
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

        // A publication substitution holds the underlying canonical value fixed
        // and leaves only the published route unavailable.
        db.execute(
            "UPDATE openings SET canonical_route=route WHERE canonical_route IS NULL",
            [],
        )?;
        db.execute_batch(
            "CREATE TEMP VIEW active_opening_routes AS
             SELECT id,repertoire_id,color,NULL AS route,start_at
             FROM main.active_opening_routes;",
        )?;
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
            reclaim_preparation(
                Preparation::Required(&cleanup_writer, &stop),
                "2024-01-04".into(),
                0,
            );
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
            let result = prune(&db, CLEANUP_DAY);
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
            prune(&db, CLEANUP_DAY)?;
            let after = cleanup_counts(&db)?;
            assert_eq!(&after[..2], &expected);
            assert!(before.into_iter().zip(after).all(|(a, b)| a - b <= 24));
            assert!(db.total_changes() - writes <= 128);
            assert_eq!(retained_cleanup_rows(&db)?, retained);
        }
        assert_eq!(cleanup_counts(&db)?, [60, 90, 0, 3]);

        db.execute("UPDATE daily_clock SET last_order_day=NULL", [])?;
        prune(&db, CLEANUP_DAY)?;
        assert_eq!(cleanup_counts(&db)?, [60, 66, 0, 3]);
        prune(&db, CLEANUP_DAY)?;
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
        prune(&db, CLEANUP_DAY)?;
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
        prune(&db, CLEANUP_DAY)?;
        assert_eq!(generation_count(&db, first)?, BATCH + 1);
        assert_eq!(generation_count(&db, abandoned)?, BATCH + 1);
        assert_eq!(reserve_due_generation(&mut db, CLEANUP_DAY)?, None);
        assert_eq!(generation_count(&db, abandoned)?, 1);
        assert_eq!(reserve_due_generation(&mut db, CLEANUP_DAY)?, None);
        assert_eq!(generation_count(&db, abandoned)?, 0);

        let replacement = reserve_due_generation(&mut db, CLEANUP_DAY)?.unwrap();
        assert!(replacement > abandoned);
        stage_due(&mut db, &draft, replacement, 0, &rows[..BATCH])?;
        prune(&db, CLEANUP_DAY)?;
        assert_eq!(generation_count(&db, first)?, BATCH + 1);
        assert_eq!(generation_count(&db, replacement)?, BATCH);
        stage_due(&mut db, &draft, replacement, BATCH, &rows[BATCH..])?;
        activate_due(&db, CLEANUP_DAY, replacement, coverage + 1)?;
        assert_eq!(day(&db, CLEANUP_DAY)?.unwrap().due_head, Some(replacement));
        for _ in 0..3 {
            prune(&db, CLEANUP_DAY)?;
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
            "INSERT INTO opening_priority(target,availability)
                    SELECT card_id,availability_version FROM prepared_queue
                    WHERE card_id LIKE 'unknown-%' ORDER BY card_id",
            [],
        )?;
        assert_eq!(tx.total_changes() - initial, 64);
        let target: String =
            tx.query_row("SELECT id FROM cards WHERE answers='[\"b1c3\"]'", [], |r| {
                r.get(0)
            })?;
        let availability: i64 = tx.query_row(
            "SELECT availability_version FROM prepared_queue WHERE card_id=?1",
            [&target],
            |r| r.get(0),
        )?;
        let (goal, created) = opening_priority::join(&tx, &target, availability)?;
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
            assert!(turn(&worker_path, &worker, now, Lane::AddNew, &mut None)?);
            assert!(turn(&worker_path, &worker, now, Lane::AddNew, &mut None)?);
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
            "SELECT c.id,p.availability_version FROM active_cards c JOIN prepared_queue p ON p.card_id=c.id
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
        tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::Openings, &mut pass))?;
        tokio::task::block_in_place(|| turn(&path, &writer, now, Lane::Order, &mut pass))?;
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
            "SELECT opening_focus,obligation FROM queue_pending WHERE card_id=?1",
            [&selected.card],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )?;
        assert_eq!(focused_again.0, request);
        assert_eq!(focused_again.1, resumed["attempt"].as_i64().unwrap());
        let corrected = opening_action(&mut db, &missed, json!({"kind":"play","movement":"c2c4"}))?;
        assert_eq!(corrected["opening"]["phase"], "complete");
        opening_action(&mut db, &corrected, json!({"kind":"leave"}))?;
        let repeat = open_study(&mut db)?.expect("focused Again");
        assert_eq!(
            crate::study_store::unanswered_card(&db)?,
            Some(selected.card)
        );
        assert!(answer_and_next(&mut db, repeat, "c2c4")?.is_none());
        assert_eq!(ordinary(&db)?, retained);
        assert_eq!(
            db.query_row("SELECT count(*) FROM attempts", [], |r| r.get::<_, i64>(0))?,
            2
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
        let ordinary_again = queue_store::select(&db, now)?.expect("ordinary Again after stop");
        assert_eq!(ordinary_again.card, root_card);
        assert_eq!(
            db.query_row(
                "SELECT obligation FROM queue_issued WHERE work=?1",
                [ordinary_again.work],
                |r| r.get::<_, i64>(0)
            )?,
            retained.0
        );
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

    #[tokio::test]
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
            "SELECT id,availability_version FROM cards JOIN prepared_queue ON card_id=id
             WHERE answers='[\"b1c3\"]'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let (goal, _) = opening_priority::join(&db, &target, version)?;
        let writer = Writer::start(db, None)?;
        let input = serde_json::from_value::<add_new::Command>(json!({
            "request":"0123456789abcdef0123456789abcdef","day":today,"dataset":dataset,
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
    fn personal_tactics_are_due_without_using_daily_allocations() -> Result<()> {
        use crate::{full_line::Move, study_summary::SummaryBucket, tactic_capture, tactic_import};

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

        let captured = open_study(&mut db)?.unwrap();
        assert_eq!(captured.summary_bucket, Some(SummaryBucket::Immediate));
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
        assert_eq!(resumed.summary_bucket, captured.summary_bucket);
        let completed =
            review::move_full_line(&mut db, move_at(2, "h4h5"), review::FullLineSurface::Study)?;
        assert!(matches!(
            completed.view.result.unwrap().rating,
            crate::learning::Rating::Good
        ));

        assert_eq!(daily_state(&db)?, before);
        let status = counts(&db, now)?.unwrap();
        assert_eq!(status["new"], 1);
        assert_eq!(status["reviews"], 1);
        assert_eq!(status["immediate"], 1);
        let ordinary = review::next(
            &mut db,
            Next {
                after: Some(captured.attempt),
                dataset: Some(puzzle.dataset.clone()),
            },
        )?
        .unwrap();
        let ordinary_card = crate::study_store::test_attempt_card(&db, ordinary.attempt)?;
        assert!(matches!(
            ordinary_card.as_str(),
            "ordinary-new" | "ordinary-review"
        ));
        assert_eq!(
            ordinary.summary_bucket,
            Some(if ordinary_card == "ordinary-new" {
                SummaryBucket::New
            } else {
                SummaryBucket::Reviews
            }),
        );
        let game_review = answer_and_next(&mut db, ordinary, "e2e4")?.unwrap();
        assert_eq!(game_review.summary_bucket, Some(SummaryBucket::Immediate));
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
        assert_eq!(counts(&db, now)?.unwrap()["immediate"], 0);
        let schedule = crate::db::learning_snapshot(&db, &first)?;
        assert_eq!(capture(&mut db, 2)?, first);
        assert_eq!(crate::db::learning_snapshot(&db, &first)?, schedule);
        order::prepare_test(&mut db, now)?;
        let mut next = review::next(
            &mut db,
            Next {
                after: Some(game_review.attempt),
                dataset: Some(puzzle.dataset.clone()),
            },
        )?;
        let mut remaining = HashSet::from([ordinary_card]);
        while let Some(issued) = next {
            let card = crate::study_store::unanswered_card(&db)?.unwrap();
            assert_eq!(
                issued.summary_bucket,
                Some(if card == "ordinary-new" {
                    SummaryBucket::New
                } else {
                    SummaryBucket::Reviews
                }),
            );
            remaining.insert(card);
            next = answer_and_next(&mut db, issued, "e2e4")?;
        }
        assert_eq!(
            remaining,
            HashSet::from(["ordinary-new".into(), "ordinary-review".into()])
        );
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
        assert_eq!(scheduled_game.summary_bucket, Some(SummaryBucket::Reviews));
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
        let issued = open_study(&mut db)?.unwrap();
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
        let mut next = review::next(
            &mut db,
            Next {
                after: Some(issued.attempt),
                dataset: Some(puzzle.dataset),
            },
        )?;
        let mut remaining = HashSet::new();
        while let Some(issued) = next {
            remaining.insert(crate::study_store::test_attempt_card(&db, issued.attempt)?);
            next = answer_and_next(&mut db, issued, "e2e4")?;
        }
        assert_eq!(
            remaining,
            HashSet::from(["!ordinary".to_owned(), "zz-review".to_owned()])
        );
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
        let issued = open_study(&mut db)?.unwrap();
        assert_eq!(
            crate::study_store::test_attempt_card(&db, issued.attempt)?,
            ordinary
        );
        assert_eq!(
            charged(&db, &day(&db, &day_at(now)?)?.unwrap(), "tactic")?,
            0
        );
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

        for expected in ["game-a", "opening", "game-b", "regular-tactic"] {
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
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "prepared_queue",
                column_name: "tactic_source",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        assert!(has_unseen_opening_commitment(&db)?);
        queue_store::hold_card(&db, &selected.card, "opening", Some(&tomorrow))?;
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
        let boundary = review::next_at(&mut db, next(None), now)?.unwrap();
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

        let scheduled = review::next_requested(
            &mut db,
            (next(Some(boundary.attempt)), Some(TacticSource::Games)),
        )?
        .unwrap();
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
        assert!(
            review::next_requested(
                &mut db,
                (next(Some(scheduled.attempt)), Some(TacticSource::Games))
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
        assert_eq!(status["reviews"], 0);
        assert_eq!(status["immediate"], 2);
        let mut next = open_study(&mut db)?;
        let mut selected = Vec::new();
        while let Some(issued) = next {
            selected.push(crate::study_store::test_attempt_card(&db, issued.attempt)?);
            next = answer_and_next(&mut db, issued, "e2e4")?;
        }
        assert_eq!(selected, ["captured", "game"]);
        assert_eq!(
            charged(&db, &day(&db, &day_at(now)?)?.unwrap(), "tactic")?,
            0
        );
        assert!(crate::db::prior_review(&db, "ordinary")?.is_none());
        assert_eq!(counts(&db, now)?.unwrap()["immediate"], 0);
        Ok(())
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
