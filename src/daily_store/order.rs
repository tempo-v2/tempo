//! Queue's bounded published order. Only the background builder reads lane policy.
use super::{Day, Preparation, Preparing, day, day_at, opening_pass, ready_work};
use crate::{
    daily_plan::{self, Group},
    queue_store,
};
use anyhow::{Context, Result, ensure};
use chrono::{NaiveDate, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::poll_fn,
    task::Poll,
    time::{Duration, Instant},
};

const WINDOW: usize = 64;
const REFILL_THRESHOLD: usize = WINDOW / 2;
const DUE_PUBLICATION_WRITE_LIMIT: u64 = 101;
// Reserve four writes for activation and publication and one for the
// authored-witness progress marker.
const DEFER_BATCH: usize = DUE_PUBLICATION_WRITE_LIMIT as usize - WINDOW - 4 - 1;
const EMPTY_WITNESS_RETRY: Duration = Duration::from_secs(1);
const EMPTY_WITNESS_ATTEMPTS: u8 = 8;

#[derive(Clone, Copy)]
pub(super) struct EmptyOrderRetry {
    revision: i64,
    transient_retries: u8,
    next: Option<Instant>,
}
const FOCUS_WITNESS_BUDGET: Duration = Duration::from_millis(500);
pub(crate) const GAME_ORDINAL: i64 = -1;
pub(crate) const RECALL_ORDINAL: i64 = -2;
const ORDER_FINISH_BUDGET: Duration = Duration::from_millis(100);
const OPENING_GROUP_BUDGET: Duration = Duration::from_millis(250);
const OPENING_REFILL_BUDGET: Duration = Duration::from_millis(25);

/// Identity of one ready prepared order. Consumers may compare it for equality.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReadyGeneration(i64);

pub(super) struct PublishedOrder {
    pub(super) generation: ReadyGeneration,
    pub(super) remaining: bool,
    pub(super) complete: bool,
    pub(super) unavailable_openings: bool,
    pub(super) empty: bool,
}

pub(super) fn published_order(db: &Connection, key: &str) -> Result<Option<PublishedOrder>> {
    let mut result = db
        .query_row(
            "SELECT head,cursor<size OR EXISTS(
                 SELECT 1 FROM study_order_entry WHERE generation=head AND ordinal=-1
             ),complete,opening_unavailable,size=0
             FROM study_order_state
             WHERE singleton=1 AND day=?1 AND basis=revision AND grouped_ready=1
               AND authored_prefix_ready=1 AND head IS NOT NULL",
            [key],
            |row| {
                Ok(PublishedOrder {
                    generation: ReadyGeneration(row.get(0)?),
                    remaining: row.get(1)?,
                    complete: row.get(2)?,
                    unavailable_openings: row.get(3)?,
                    empty: row.get(4)?,
                })
            },
        )
        .optional()?;
    if let Some(order) = &mut result {
        let recall: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM study_order_entry WHERE generation=?1 AND ordinal=?2)",
            (order.generation.0, RECALL_ORDINAL), |row| row.get(0),
        )?;
        if recall && super::focus::active_request(db,key)?.is_none() {
            order.remaining = true;
            order.empty = false;
        }
    }
    Ok(result)
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub card: String,
    pub kind: String,
    pub availability: i64,
    pub schedule: i64,
    pub affects_kind_order: bool,
    pub balance: Option<i64>,
    pub pending_after: Option<i64>,
    pub pending_accepted_at: Option<i64>,
    pub obligation: Option<i64>,
    pub opening_retry: Option<i64>,
    pub recall_generation: Option<i64>,
    pub generation: i64,
    pub ordinal: i64,
    pub opening_pass: Option<String>,
    pub opening_prepared: Option<String>,
    pub opening_singleton: Option<String>,
}

pub(crate) fn head(db: &Connection, key: &str) -> Result<Option<Entry>> {
    let (generation, cursor, size, complete): (i64, i64, i64, bool) = db
        .query_row(
            "SELECT head,cursor,size,complete FROM study_order_state
             WHERE singleton=1 AND day=?1 AND basis=revision AND grouped_ready=1
               AND authored_prefix_ready=1 AND head IS NOT NULL",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .ok_or(Preparing)?;
    let regular = if cursor < size { read_entry(db, generation, cursor)? } else { None };
    if regular.as_ref().is_some_and(|entry| {
        crate::queue_store::is_immediate_priority(entry.pending_after)
    }) {
        return Ok(regular);
    }
    if let Some(entry) = read_entry(db, generation, RECALL_ORDINAL)?
        && super::focus::active_request(db, key)?.is_none()
    {
        return Ok(Some(entry));
    }
    if let Some(entry) = read_entry(db, generation, GAME_ORDINAL)? {
        return Ok(Some(entry));
    }
    if cursor == size {
        ensure!(complete, Preparing);
        return Ok(None);
    }
    Ok(Some(regular.ok_or(Preparing)?))
}

fn read_entry(db: &Connection, generation: i64, ordinal: i64) -> Result<Option<Entry>> {
    Ok(db.query_row(
        "SELECT card,kind,availability,schedule,balance,pending_after,pending_accepted_at,obligation,opening_pass,affects_kind_order,recall_generation
         FROM study_order_entry WHERE generation=?1 AND ordinal=?2",
        (generation,ordinal), |r| Ok(Entry { card:r.get(0)?, kind:r.get(1)?, availability:r.get(2)?,
            schedule:r.get(3)?, balance:r.get(4)?, pending_after:r.get(5)?, pending_accepted_at:r.get(6)?,
            obligation:r.get(7)?, opening_retry:None, recall_generation:r.get(10)?, generation, ordinal, opening_pass:r.get(8)?, affects_kind_order:r.get(9)?,
            opening_prepared: None, opening_singleton: None }),
    ).optional()?)
}

pub(crate) fn opening_content(
    db: &Connection, entry: &Entry, singleton: bool,
) -> Result<(String, Option<String>)> {
    let sql = if singleton {
        "SELECT opening_prepared,opening_singleton FROM study_order_entry WHERE (generation,ordinal)=(?1,?2)"
    } else {
        "SELECT opening_prepared,NULL FROM study_order_entry WHERE (generation,ordinal)=(?1,?2)"
    };
    db.query_row(sql, (entry.generation, entry.ordinal), |row| {
        Ok((row.get::<_, Option<String>>(0)?.unwrap_or_default(), row.get::<_, Option<String>>(1)?))
    }).optional()?.ok_or_else(|| Preparing.into())
}

pub(crate) fn discard_game_entry(db: &Connection, entry: &Entry) -> Result<()> {
    ensure!(entry.ordinal == GAME_ORDINAL, Preparing);
    db.execute(
        "DELETE FROM study_order_entry WHERE generation=?1 AND ordinal=?2",
        (entry.generation, entry.ordinal),
    )?;
    Ok(())
}

pub(crate) fn invalidate_head(db: &Connection, entry: &Entry) -> Result<()> {
    if entry.ordinal == RECALL_ORDINAL {
        db.execute("DELETE FROM study_order_entry WHERE generation=?1 AND ordinal=?2", (entry.generation,entry.ordinal))?;
        return Ok(());
    }
    if entry.ordinal == GAME_ORDINAL {
        return discard_game_entry(db, entry);
    }
    db.execute(
        "UPDATE study_order_state SET basis=NULL,revision=revision+1
         WHERE singleton=1 AND head=?1 AND cursor=?2 AND basis=revision",
        (entry.generation, entry.ordinal),
    )?;
    Ok(())
}

pub(crate) enum DeferredHead {
    Missing,
    RetrySelection,
    Preparing,
}

pub(crate) fn defer_route(db: &Connection, key: &str, entry: &Entry) -> Result<DeferredHead> {
    if entry.ordinal == GAME_ORDINAL {
        discard_game_entry(db, entry)?;
        return Ok(DeferredHead::RetrySelection);
    }
    db.execute(
        "INSERT OR IGNORE INTO study_order_route_defer(day,card,availability,schedule,authoring)
         VALUES(?1,?2,?3,?4,(SELECT authoring FROM daily_clock))",
        (key, &entry.card, entry.availability, entry.schedule),
    )?;
    invalidate_head(db, entry)?;
    Ok(DeferredHead::Preparing)
}

/// A new spaced retry for an already selected tactic cannot outrank one
/// other ready target. Retain exactly that proven successor after the insert.
pub(crate) fn before_tactic_retry(db: &Connection, key: &str, card: &str) -> Result<Option<i64>> {
    Ok(db.query_row(
        "SELECT s.revision FROM study_order_state s
         CROSS JOIN study_order_entry e ON (e.generation,e.ordinal)=(s.head,s.cursor)
         CROSS JOIN queue_state q ON q.singleton=1
         WHERE s.singleton=1 AND s.day=?1 AND s.basis=s.revision AND s.cursor<s.size
           AND e.card<>?2 AND (e.pending_after IS NULL OR e.pending_after<=q.selected)
           AND EXISTS(SELECT 1 FROM queue_issued WHERE card_id=?2 AND kind='tactic')
           AND NOT EXISTS(SELECT 1 FROM queue_pending WHERE card_id=?2)",
        (key, card),
        |row| row.get(0),
    ).optional()?)
}

pub(crate) fn retain_retry_successor(db: &Connection, revision: i64) -> Result<()> {
    // The insert advanced the revision once. Nothing after that single
    // successor is claimed current until the required planner has rebuilt it.
    db.execute(
        "UPDATE study_order_state SET size=cursor+1,complete=0,basis=revision
         WHERE singleton=1 AND basis=?1 AND revision=?1+1",
        [revision],
    )?;
    Ok(())
}

pub(crate) fn advance(db: &Connection, key: &str, entry: &Entry) -> Result<()> {
    if entry.ordinal == RECALL_ORDINAL {
        ensure!(db.execute("DELETE FROM study_order_entry WHERE generation=?1 AND ordinal=?2", (entry.generation,entry.ordinal))? == 1, Preparing);
        return Ok(());
    }
    if entry.ordinal == GAME_ORDINAL {
        discard_game_entry(db, entry)?;
        // This selection incremented the counter without consuming an ordinary
        // row. Each remaining row now sees one more preceding selection. An
        // indexed existence check finds any threshold crossed in that window.
        db.execute(
            "UPDATE study_order_state SET basis=NULL,revision=revision+1
             WHERE singleton=1 AND day=?1 AND head=?2 AND basis=revision AND cursor<size
               AND EXISTS(
                 SELECT 1 FROM queue_state q
                 CROSS JOIN queue_pending p INDEXED BY queue_pending_order
                 WHERE q.singleton=1 AND p.available_after>=q.selected
                   AND p.available_after<q.selected+(study_order_state.size-study_order_state.cursor)
               )",
            (key, entry.generation),
        )?;
        return Ok(());
    }
    // The exact effects of this head were included in the published successors.
    // This runs in the same writer transaction as committing the slot and lease.
    let moved = db.execute(
        "UPDATE study_order_state SET cursor=cursor+1,basis=revision
        WHERE singleton=1 AND head=?1 AND cursor=?2 AND day=?3",
        (entry.generation, entry.ordinal, key),
    )?;
    ensure!(moved == 1, Preparing);
    if let Some(balance) = entry.balance {
        db.execute(
            "UPDATE daily_day SET mix_balance=?2 WHERE day=?1",
            (key, balance),
        )?;
    }
    Ok(())
}

#[derive(Clone)]
struct Pending {
    entry: Entry,
    after: i64,
    review: i64,
    intro: i64,
}

struct Input {
    revision: i64,
    key: String,
    selected: i64,
    last: Option<String>,
    balance: i64,
    reviews: i64,
    introductions: i64,
    lanes_ready: bool,
    focus: Option<super::focus::Scope>,
    focus_unavailable: bool,
    route_deferred: bool,
    missing_witnesses: Vec<(String, i64, i64)>,
    paused_witnesses: Vec<(String, i64, i64)>,
    transient_witness_failure: bool,
    retry_scan_pending: bool,
    focus_deadline: Option<Instant>,
    review: [VecDeque<Entry>; 2],
    intro: [VecDeque<Entry>; 2],
    immediate: VecDeque<Entry>,
    pending: VecDeque<Pending>,
    retained: Vec<(Entry, opening_pass::Member)>,
    day: Day,
    remaining: usize,
}

/// Queue-owned captured base facts are read only while building an order.
fn capture_base_window(db: &Connection, remaining: &mut usize, now: i64) -> Result<(Vec<Entry>, Vec<Entry>, Option<i64>)> {
    let mut priority = Vec::new();
    let mut ordinary = Vec::new();
    for (index, sql) in [
        "SELECT card_id,availability_version,schedule_version,capture_pending_after,capture_pending_accepted_at,capture_pending_obligation,0 FROM prepared_queue INDEXED BY queue_capture_base_priority WHERE kind='tactic' AND tactic_source='captured' AND active=1 AND tactic_hold_until IS NULL AND capture_base_enabled=1 AND capture_pending_after < -1 ORDER BY capture_pending_after,capture_pending_accepted_at,card_id LIMIT 64",
        "SELECT card_id,availability_version,schedule_version,NULL,NULL,NULL,1 FROM prepared_queue INDEXED BY queue_capture_base_due WHERE kind='tactic' AND tactic_source='captured' AND active=1 AND tactic_hold_until IS NULL AND capture_base_enabled=1 AND reserved=0 AND due_at<=?1 ORDER BY due_at,card_id LIMIT 64",
        "SELECT card_id,availability_version,schedule_version,NULL,NULL,NULL,0 FROM prepared_queue INDEXED BY queue_capture_base_unseen WHERE kind='tactic' AND tactic_source='captured' AND active=1 AND tactic_hold_until IS NULL AND capture_base_enabled=1 AND reserved=0 AND due_at IS NULL ORDER BY availability_version,card_id LIMIT 64",
    ].into_iter().enumerate() {
        let output = if index == 0 { &mut priority } else { &mut ordinary };
        let mut stmt = db.prepare_cached(sql)?;
        let mut rows = if sql.contains("?1") { stmt.query([now])? } else { stmt.query([])? };
        while let Some(row) = rows.next()? {
            let card: String = row.get(0)?;
            let Some(left) = remaining.checked_sub(card.len()+std::mem::size_of::<Entry>()) else { break };
            *remaining = left;
            output.push(Entry { card,kind:"tactic".into(),availability:row.get(1)?,schedule:row.get(2)?,
                pending_after:row.get(3)?,pending_accepted_at:row.get(4)?,obligation:row.get(5)?,
                affects_kind_order:row.get(6)?,balance:None,opening_retry:None,recall_generation:None,
                generation:0,ordinal:0,opening_pass:None,opening_prepared:None,opening_singleton:None });
            if output.len() >= WINDOW { break; }
        }
    }
    let next_due = db.query_row(
        "SELECT due_at FROM prepared_queue INDEXED BY queue_capture_base_due
         WHERE kind='tactic' AND tactic_source='captured' AND active=1 AND tactic_hold_until IS NULL
           AND capture_base_enabled=1 AND reserved=0 AND due_at>?1 ORDER BY due_at,card_id LIMIT 1",
        [now], |row| row.get(0),
    ).optional()?;
    Ok((priority,ordinary,next_due))
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        card: r.get(0)?,
        kind: r.get(1)?,
        availability: r.get(2)?,
        schedule: r.get(3)?,
        affects_kind_order: true,
        balance: None,
        pending_after: None,
        pending_accepted_at: None,
        obligation: None,
        opening_retry: None,
        recall_generation: None,
        generation: 0,
        ordinal: 0,
        opening_pass: None,
        opening_prepared: None,
        opening_singleton: None,
    })
}

fn charge_capture(row: &rusqlite::Row<'_>, remaining: &mut usize) -> Result<()> {
    use rusqlite::types::ValueRef;

    let bytes = |column| match row.get_ref(column) {
        Ok(ValueRef::Text(value)) => Ok(value.len()),
        _ => Err(anyhow::anyhow!("Invalid prepared Queue identity")),
    };
    let cost = std::mem::size_of::<Pending>() + bytes(0)? + bytes(1)?;
    ensure!(
        cost <= *remaining,
        "Study order capture exceeds its byte budget"
    );
    *remaining -= cost;
    Ok(())
}

async fn read_lane(
    db: &Connection,
    day: &Day,
    kind: &str,
    review: bool,
    remaining: &mut usize,
    route_deferred: &mut bool,
    quantum: &super::Quantum,
) -> Result<VecDeque<Entry>> {
    let (sql, generation) = if review {
        (
            "WITH page AS MATERIALIZED (
               SELECT card_id,kind,ordinal,schedule_version
               FROM daily_due WHERE day=?1 AND kind=?2 AND generation=?3 AND ordinal>?4
               ORDER BY ordinal LIMIT ?6)
             SELECT d.card_id,d.kind,p.availability_version,p.schedule_version,d.ordinal,
                coalesce(p.active=1 AND p.reserved=0 AND p.schedule_version=d.schedule_version
                AND (p.kind<>'tactic' OR p.tactic_source IS NOT 'captured' OR p.capture_base_enabled=1)
                AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
                AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1)),0),p.kind='opening' AND EXISTS(
                    SELECT 1 FROM study_order_route_defer excluded WHERE
                    (excluded.day,excluded.card,excluded.availability,excluded.schedule,excluded.authoring)
                    =(?1,p.card_id,p.availability_version,p.schedule_version,(SELECT authoring FROM daily_clock))),p.kind='opening' AND EXISTS(
                    SELECT 1 FROM study_order_retry_defer parked WHERE
                    (parked.day,parked.card,parked.availability,parked.schedule,parked.authoring,parked.epoch)
                    =(?1,p.card_id,p.availability_version,p.schedule_version,
                       (SELECT authoring FROM daily_clock),(SELECT epoch FROM study_order_retry_state)))
             FROM page d LEFT JOIN prepared_queue p ON p.card_id=d.card_id ORDER BY d.ordinal",
            day.due_head,
        )
    } else {
        (
            "WITH page AS MATERIALIZED (
               SELECT card_id,kind,ordinal,availability_version
               FROM daily_new INDEXED BY daily_new_head
               WHERE day=?1 AND kind=?2 AND generation=?3 AND committed=0 AND waiting=0 AND (ordinal,card_id)>(?4,?5)
               ORDER BY ordinal,card_id LIMIT ?6)
             SELECT n.card_id,n.kind,p.availability_version,p.schedule_version,n.ordinal,
                coalesce(p.active=1 AND p.reserved=0 AND p.due_at IS NULL AND p.tactic_source IS NULL
                AND p.availability_version=n.availability_version
                AND (p.kind<>'tactic' OR p.tactic_source IS NOT 'captured' OR p.capture_base_enabled=1)
                AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
                AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1)),0),p.kind='opening' AND EXISTS(
                    SELECT 1 FROM study_order_route_defer excluded WHERE
                    (excluded.day,excluded.card,excluded.availability,excluded.schedule,excluded.authoring)
                    =(?1,p.card_id,p.availability_version,p.schedule_version,(SELECT authoring FROM daily_clock))),p.kind='opening' AND EXISTS(
                    SELECT 1 FROM study_order_retry_defer parked WHERE
                    (parked.day,parked.card,parked.availability,parked.schedule,parked.authoring,parked.epoch)
                    =(?1,p.card_id,p.availability_version,p.schedule_version,
                       (SELECT authoring FROM daily_clock),(SELECT epoch FROM study_order_retry_state)))
             FROM page n LEFT JOIN prepared_queue p ON p.card_id=n.card_id ORDER BY n.ordinal,n.card_id",
             Some(day.head(kind)),
        )
    };
    let mut statement = db.prepare_cached(sql)?;
    let mut after = (i64::MIN, String::new());
    let mut entries = VecDeque::new();
    while entries.len() <= WINDOW {
        quantum.checkpoint().await;
        let mut rows = statement.query((&day.key, kind, generation, after.0, &after.1, super::BATCH))?;
        let mut scanned = 0;
        while let Some(value) = rows.next()? {
            after = (value.get(4)?, value.get(0)?);
            scanned += 1;
            if value.get::<_, bool>(5)? {
                if value.get::<_, Option<bool>>(6)?.unwrap_or_default() {
                    *route_deferred = true;
                    continue;
                }
                if value.get::<_, Option<bool>>(7)?.unwrap_or_default() {
                    continue;
                }
                charge_capture(value, remaining)?;
                entries.push_back(row(value)?);
                if entries.len() > WINDOW {
                    break;
                }
            }
        }
        if scanned < super::BATCH {
            break;
        }
    }
    Ok(entries)
}

#[cfg(test)]
fn capture(db: &Connection, key: &str, replacement: Option<LaneReplacement>) -> Result<Option<Input>> {
    crate::daily_plan::complete_inline(capture_resumable(
        db,
        key,
        replacement,
        Instant::now() + super::READ_BUDGET,
        None,
        &super::Quantum::default(),
    ))
}

struct FocusInput {
    scope: super::focus::Scope,
    ready: bool,
    intro: VecDeque<Entry>,
    pending: VecDeque<Pending>,
    route_deferred: bool,
}

async fn capture_focus_input(
    db: &Connection,
    day: &Day,
    remaining: &mut usize,
    quantum: &super::Quantum,
) -> Result<Option<FocusInput>> {
    let Some(scope) = super::focus::scope(db, &day.key)? else {
        return Ok(None);
    };
    let selector = if scope.line.is_some() {
        #[cfg(test)]
        super::delay_focus_capture_for_test(quantum).await;
        let cards = scope.cards_resumable(db, &async || {
            quantum.checkpoint().await;
            false
        }).await?.expect("capture deadline is enforced by the caller");
        serde_json::to_string(
            &cards.iter().filter(|entry| entry.teachable).map(|entry| &entry.card).collect::<Vec<_>>(),
        )?
    } else {
        String::new()
    };
    let ready = day.openings_ready(&super::clock(db)?)
        && super::pending_unlock(db, day.opening_head)?.is_none();
    let mut route_deferred = false;
    let intro = if ready && !day.opening_paused && day.opening_limit > 0 {
        read_lane(db, day, "opening", false, remaining, &mut route_deferred, quantum).await?
    } else {
        VecDeque::new()
    };
    #[cfg(test)]
    super::later_focus_capture_for_test(db, quantum).await;
    let pending = read_pending(db, day, ready, false, false, Some((&scope, &selector)), remaining, &mut route_deferred, quantum).await?;
    Ok(Some(FocusInput { scope, ready, intro, pending, route_deferred }))
}

async fn capture_optional_focus(
    db: &Connection,
    day: &Day,
    remaining: &mut usize,
    capture_deadline: Instant,
    replacing_due: bool,
    stop: Option<&tokio::sync::watch::Receiver<bool>>,
    quantum: &super::Quantum,
) -> Result<(Option<Option<FocusInput>>, Instant)> {
    let now = Instant::now();
    let finish = capture_deadline.checked_sub(ORDER_FINISH_BUDGET).unwrap_or(now);
    // Due can publish independently. Ordinary Order keeps its existing
    // capture budget so a large valid Focus can still finish on its own.
    let deadline = if replacing_due { (now + FOCUS_WITNESS_BUDGET).min(finish) } else { finish };
    let stopping = || stop.is_some_and(|stop| *stop.borrow());
    let stopped = || Instant::now() >= deadline || stopping();
    if stopped() {
        ensure!(!stopping(), crate::writer::Unavailable);
        return Ok((None, deadline));
    }
    quantum.limit_sql(db, deadline, stop);
    let focus = {
        let mut work = std::pin::pin!(capture_focus_input(db, day, remaining, quantum));
        poll_fn(|context| {
            if stopped() {
                return Poll::Ready(None);
            }
            let outcome = work.as_mut().poll(context);
            if stopped() {
                Poll::Ready(None)
            } else {
                outcome.map(Some)
            }
        }).await
    };
    quantum.limit_sql(db, capture_deadline, stop);
    ensure!(!stopping(), crate::writer::Unavailable);
    Ok((focus.and_then(Result::ok), deadline))
}

async fn capture_resumable(
    db: &Connection,
    key: &str,
    replacement: Option<LaneReplacement>,
    capture_deadline: Instant,
    stop: Option<&tokio::sync::watch::Receiver<bool>>,
    quantum: &super::Quantum,
) -> Result<Option<Input>> {
    if !queue_store::prepared(db)? {
        return Ok(None);
    }
    let revision = db.query_row(
        "SELECT revision FROM study_order_state WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    let Some(mut day) = day(db, key)? else {
        return Ok(None);
    };
    match replacement {
        Some(LaneReplacement::Opening(head)) => day.opening_head = head,
        Some(LaneReplacement::Due(head)) => day.due_head = Some(head),
        None => {}
    }
    let (selected, last) = db.query_row(
        "SELECT selected,last_kind FROM queue_state WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // All captured streams share this byte budget.
    let mut remaining = super::CAPTURE_BYTES - std::mem::size_of::<Input>() - key.len();
    let (focus, focus_deadline) = capture_optional_focus(
        db,
        &day,
        &mut remaining,
        capture_deadline,
        matches!(replacement, Some(LaneReplacement::Due(_))),
        stop,
        quantum,
    ).await?;
    if !matches!(focus, Some(None)) {
        let focus_unavailable = focus.is_none();
        let (scope, ready, intro, mut pending, route_deferred) = match focus.flatten() {
            Some(input) => (Some(input.scope), input.ready, input.intro, input.pending, input.route_deferred),
            None => (None, false, VecDeque::new(), VecDeque::new(), false),
        };
        let retained = capture_opening_prefix(
            db, &day, scope.as_ref(), &mut remaining, capture_deadline, stop, quantum,
        );
        let retry_scan_pending = if scope.is_some() {
            add_opening_retry_offers(db, &day, revision, scope.as_ref(), &mut pending, &mut remaining,
                capture_deadline, stop, quantum).await?
        } else {
            false
        };
        return Ok(Some(Input {
            revision,
            key: key.to_owned(),
            selected,
            last,
            balance: day.mix_balance,
            reviews: 0,
            introductions: intro.len() as i64,
            lanes_ready: ready,
            focus: scope,
            focus_unavailable,
            route_deferred,
            missing_witnesses: Vec::new(),
            paused_witnesses: Vec::new(),
            transient_witness_failure: focus_unavailable,
            retry_scan_pending,
            focus_deadline: Some(focus_deadline),
            review: [VecDeque::new(), VecDeque::new()],
            intro: [intro, VecDeque::new()],
            immediate: VecDeque::new(),
            pending,
            retained,
            day,
            remaining,
        }));
    }
    let work = ready_work(db, &day)?;
    let immediate = read_immediate(db, &day.key, &mut remaining, quantum).await?;
    let mut route_deferred = false;
    let mut pending = read_pending(
        db, &day, work.openings, work.tactics, false, None, &mut remaining, &mut route_deferred, quantum,
    ).await?;
    let tactics = read_pending(
        db, &day, false, work.tactics, true, None, &mut remaining, &mut route_deferred, quantum,
    ).await?;
    // The opening prefix cannot hide a ready tactic retry past its window.
    pending.retain(|entry| entry.entry.kind != "tactic");
    pending.extend(tactics);
    pending.make_contiguous().sort_unstable_by(|a, b|
        (a.after, a.entry.pending_accepted_at, &a.entry.card)
            .cmp(&(b.after, b.entry.pending_accepted_at, &b.entry.card))
    );
    let review = [
        read_lane(db, &day, "opening", true, &mut remaining, &mut route_deferred, quantum).await?,
        read_lane(db, &day, "tactic", true, &mut remaining, &mut route_deferred, quantum).await?,
    ];
    let intro = [
        if work.openings {
            read_lane(db, &day, "opening", false, &mut remaining, &mut route_deferred, quantum).await?
        } else {
            VecDeque::new()
        },
        if work.tactics {
            read_lane(db, &day, "tactic", false, &mut remaining, &mut route_deferred, quantum).await?
        } else {
            VecDeque::new()
        },
    ];
    let retained = capture_opening_prefix(
        db, &day, None, &mut remaining, capture_deadline, stop, quantum,
    );
    let retry_scan_pending = add_opening_retry_offers(db, &day, revision, None, &mut pending, &mut remaining,
        capture_deadline, stop, quantum).await?;
    pending.make_contiguous().sort_unstable_by(|a, b|
        (a.after, a.entry.pending_accepted_at, &a.entry.card)
            .cmp(&(b.after, b.entry.pending_accepted_at, &b.entry.card))
    );
    Ok(Some(Input {
        revision,
        key: key.to_owned(),
        selected,
        last,
        balance: day.mix_balance,
        reviews: work.reviews,
        introductions: work.introductions,
        lanes_ready: day.due_head.is_some() && !work.openings_pending && !work.tactics_pending,
        focus: None,
        focus_unavailable: false,
        route_deferred,
        missing_witnesses: Vec::new(),
        paused_witnesses: Vec::new(),
        transient_witness_failure: false,
        retry_scan_pending,
        focus_deadline: None,
        review,
        intro,
        immediate,
        pending,
        retained,
        day,
        remaining,
    }))
}

fn capture_opening_prefix(
    db: &Connection,
    day: &Day,
    focus: Option<&super::focus::Scope>,
    remaining: &mut usize,
    deadline: Instant,
    stop: Option<&tokio::sync::watch::Receiver<bool>>,
    quantum: &super::Quantum,
) -> Vec<(Entry, opening_pass::Member)> {
    let now = Instant::now();
    let limit = (now + OPENING_REFILL_BUDGET).min(deadline.checked_sub(ORDER_FINISH_BUDGET).unwrap_or(now));
    if limit <= now {
        return Vec::new();
    }
    quantum.limit_sql(db, limit, stop);
    let expired = || Instant::now() >= limit || stop.is_some_and(|stop| *stop.borrow());
    let prefix = compatible_opening_prefix(db, day, focus, remaining, &expired);
    quantum.limit_sql(db, deadline, stop);
    if expired() {
        return Vec::new();
    }
    prefix.unwrap_or_default()
}

pub(super) fn has_continuing_pass(db: &Connection, day: &Day, deadline: Instant) -> Result<bool> {
    let deadline = deadline.min(Instant::now() + OPENING_REFILL_BUDGET);
    let mut remaining = super::CAPTURE_BYTES;
    Ok(!compatible_opening_prefix(db, day, None, &mut remaining, &|| Instant::now() >= deadline)?.is_empty())
}

/// Keep up to three exact members of an issued pass at the head of a refill.
/// Its Queue cursor is independent of the Study run and the captured rank.
fn compatible_opening_prefix(
    db: &Connection,
    day: &Day,
    focus: Option<&super::focus::Scope>,
    remaining: &mut usize,
    expired: &impl Fn() -> bool,
) -> Result<Vec<(Entry, opening_pass::Member)>> {
    ensure!(!expired(), Preparing);
    let current: Option<(i64, i64, i64, String, usize)> = db.query_row(
        "SELECT s.head,s.cursor,s.size,p.plan,p.cursor
         FROM queue_opening_pass p CROSS JOIN study_order_state s
         WHERE p.singleton=1 AND p.day=?1 AND p.opening_prepared IS NOT NULL
           AND s.singleton=1 AND s.day=?1 AND s.basis=s.revision
           AND s.grouped_ready=1 AND s.authored_prefix_ready=1 AND s.cursor<s.size",
        [&day.key],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    ).optional()?;
    ensure!(!expired(), Preparing);
    let Some((generation, cursor, size, raw, next)) = current else { return Ok(Vec::new()) };
    let Ok(plan) = serde_json::from_str::<opening_pass::Pass>(&raw) else { return Ok(Vec::new()) };
    ensure!(!expired(), Preparing);
    let active_focus = if focus.is_some() { super::focus::active_request(db, &day.key)? } else { None };
    ensure!(!expired(), Preparing);
    if plan.focus != active_focus {
        return Ok(Vec::new());
    }
    let mut prefix = Vec::new();
    for (ordinal, member) in (cursor..size).zip(plan.members.into_iter().skip(next))
        .take(opening_pass::MAX_GROUP_MEMBERS - 1)
    {
        ensure!(!expired(), Preparing);
        let Some(mut entry) = read_entry(db, generation, ordinal)? else { break };
        ensure!(!expired(), Preparing);
        if !member.matches(&entry) || !member.remains_ready(db, day, plan.focus.as_deref())? {
            break;
        }
        ensure!(!expired(), Preparing);
        let Ok((prepared, _)) = opening_content(db, &entry, false) else { break };
        ensure!(!expired(), Preparing);
        if prepared.is_empty() {
            break;
        }
        let bytes = prepared.len() + entry.opening_pass.as_ref().map_or(0, String::len) + entry.card.len();
        let Some(left) = remaining.checked_sub(bytes) else { break };
        *remaining = left;
        entry.opening_prepared = Some(prepared);
        prefix.push((entry, member));
    }
    ensure!(!expired(), Preparing);
    Ok(prefix)
}

async fn read_immediate(
    db: &Connection, day: &str, remaining: &mut usize, quantum: &super::Quantum,
) -> Result<VecDeque<Entry>> {
    let mut entries = VecDeque::new();
    let mut captured = db.prepare_cached(
        "SELECT card_id,kind,availability_version,schedule_version
         FROM prepared_queue INDEXED BY queue_capture_base_unseen
         WHERE kind='tactic' AND tactic_source='captured' AND active=1 AND tactic_hold_until IS NULL AND capture_base_enabled=1 AND reserved=0 AND due_at IS NULL
         ORDER BY availability_version,card_id LIMIT ?1",
    )?;
    let mut games = db.prepare_cached(
        "SELECT card_id,kind,availability_version,schedule_version
         FROM prepared_queue INDEXED BY prepared_immediate_game
         WHERE active=1 AND reserved=0 AND due_at IS NULL
           AND tactic_source='games' AND tactic_hold_until IS NULL
           AND game_played_day=?1
         ORDER BY availability_version,card_id LIMIT ?2",
    )?;
    let mut rows = captured.query([WINDOW])?;
    while let Some(value) = rows.next()? {
        charge_capture(value, remaining)?;
        let mut entry = row(value)?;
        entry.affects_kind_order = false;
        entries.push_back(entry);
    }
    let capacity = WINDOW - entries.len();
    if capacity > 0 {
        let first = super::game_puzzle_start(day)?.parse::<NaiveDate>()?;
        let mut candidates = std::collections::BTreeMap::new();
        for date in first.iter_days().take(super::GAME_PUZZLE_DAYS as usize) {
            quantum.checkpoint().await;
            let mut rows = games.query((date.to_string(), capacity))?;
            while let Some(value) = rows.next()? {
                charge_capture(value, remaining)?;
                let mut entry = row(value)?;
                entry.affects_kind_order = false;
                candidates.insert((entry.availability, entry.card.clone()), entry);
                if candidates.len() > capacity {
                    candidates.pop_last();
                }
            }
        }
        entries.extend(candidates.into_values());
    }
    Ok(entries)
}

/// Resume through examined ineligible candidates without pushing back the
/// unrelated mix or restarting from the same oldest held or withdrawn route.
pub(super) struct OpeningRetryScan {
    revision: i64,
    day: String,
    scope: Option<(String, String, Option<String>)>,
    after: (i64, i64),
    revisit: bool,
}

async fn add_opening_retry_offers(
    db: &Connection,
    day: &Day,
    revision: i64,
    focus: Option<&super::focus::Scope>,
    pending: &mut VecDeque<Pending>,
    remaining: &mut usize,
    deadline: Instant,
    stop: Option<&tokio::sync::watch::Receiver<bool>>,
    quantum: &super::Quantum,
) -> Result<bool> {
    let focus = focus.map(|scope| (scope.repertoire.as_str(), scope.color.as_str(), scope.line.as_deref()));
    let mut offers = Vec::new();
    if !crate::opening_retry::has_pending(db)? {
        return Ok(false);
    }
    let recent = crate::opening_retry::recent(db)?;
    let limit = (Instant::now() + OPENING_REFILL_BUDGET)
        .min(deadline.checked_sub(ORDER_FINISH_BUDGET).unwrap_or(deadline));
    let scope = focus.map(|(r,c,l)| (r.to_owned(), c.to_owned(), l.map(str::to_owned)));
    let beginning = (i64::MIN, i64::MIN);
    let (mut cursor, revisit) = quantum.opening_retry_scan.borrow().as_ref()
        .filter(|scan| scan.revision == revision && scan.day == day.key && scan.scope == scope)
        .map_or((beginning, false), |scan| (scan.after, scan.revisit));
    let mut at_end = false;
    quantum.limit_sql(db, limit, stop);
    let capture = async {
        while offers.len() < WINDOW && Instant::now() < limit && !stop.is_some_and(|stop| *stop.borrow()) {
            quantum.checkpoint().await;
            let (page, next) = crate::opening_retry::candidate_page(db, &day.key, 16, focus, &recent, cursor)?;
            for candidate in page {
                let Some(left) = remaining.checked_sub(candidate.card.len() + std::mem::size_of::<Pending>()) else {
                    return Ok(());
                };
                *remaining = left;
                cursor = (candidate.after, candidate.assessment);
                offers.push(Pending {
                    entry: Entry {
                        card: candidate.card,
                        kind: "opening".to_owned(),
                        availability: candidate.availability,
                        schedule: candidate.schedule,
                        affects_kind_order: true,
                        balance: None,
                        pending_after: None,
                        pending_accepted_at: None,
                        obligation: None,
                        opening_retry: Some(candidate.assessment),
                        recall_generation: None,
                        generation: 0,
                        ordinal: 0,
                        opening_pass: None,
                        opening_prepared: None,
                        opening_singleton: None,
                    },
                    after: 0,
                    review: 0,
                    intro: 0,
                });
                if offers.len() == WINDOW {
                    return Ok(());
                }
            }
            let Some(next) = next else {
                at_end = true;
                break;
            };
            cursor = next;
        }
        Ok(())
    }.await;
    quantum.limit_sql(db, deadline, stop);
    if let Err(error) = capture && !super::interrupted(&error) {
        return Err(error);
    }
    let scanning = (!at_end || revisit) && recent.len() >= 3;
    quantum.opening_retry_scan.replace(scanning.then(|| OpeningRetryScan {
        revision, day: day.key.clone(), scope,
        after: if at_end { beginning } else { cursor },
        revisit: !at_end && revisit,
    }));
    // Immediate tactics retain priority; a ready checkpoint precedes the
    // remaining normal mix so prepared suffixes can only follow its gate.
    let at = pending.iter().take_while(|p| p.after < 0).count();
    for (offset, offer) in offers.into_iter().enumerate() {
        pending.insert(at + offset, offer);
    }
    Ok(scanning)
}

/// Revision-scoped bounded continuation across confirmation threshold ranges.
pub(super) struct RecallScan { revision: i64, day: String, source_generation: Option<i64>, after: (i64, i64) }

async fn add_recall_offers(
    db: &Connection, day: &str, revision: i64, source_generation: Option<i64>, pending: &mut VecDeque<Pending>,
    remaining: &mut usize, deadline: Instant, stop: Option<&tokio::sync::watch::Receiver<bool>>,
    quantum: &super::Quantum,
) -> Result<bool> {
    let recent = crate::opening_retry::recent(db)?;
    let scan_slot = &quantum.source_recall_scan;
    if recent.len() < 3 { scan_slot.replace(None); return Ok(false); }
    let mut cursor = scan_slot.borrow().as_ref()
        .filter(|scan| scan.revision==revision && scan.day==day && scan.source_generation==source_generation)
        .map_or((i64::MIN, i64::MIN), |scan| scan.after);
    let limit = (Instant::now()+OPENING_REFILL_BUDGET)
        .min(deadline.checked_sub(ORDER_FINISH_BUDGET).unwrap_or(deadline));
    let mut added = 0;
    let mut more = false;
    quantum.limit_sql(db, limit, stop);
    'pages: while added < WINDOW && Instant::now()<limit && !stop.is_some_and(|s| *s.borrow()) {
        quantum.checkpoint().await;
        let mut page = Vec::new();
        for required in 3..=15usize.min(recent.len()) {
            let mut rows = crate::capture_recall_queue::candidates(db,required as u8,recent[required-1].1,cursor,16)?;
            page.append(&mut rows);
        }
        page.sort_unstable_by_key(|item| (item.after_completion,item.generation));
        page.truncate(16);
        if page.is_empty() { more=false; break; }
        more=page.len()==16;
        for offer in page {
            let previous_cursor=cursor;
            cursor=(offer.after_completion,offer.generation);
            let ready=recent.iter().filter(|(card,_)| card!=&offer.card)
                .nth(usize::from(offer.required)-1)
                .is_some_and(|(_,sequence)| *sequence>offer.after_completion);
            if !ready { continue; }
            let eligible: bool=db.query_row(
                "SELECT EXISTS(SELECT 1 FROM prepared_queue p JOIN queue_capture_recall_coverage c ON c.card=p.card_id
                   WHERE p.card_id=?1 AND p.kind='tactic' AND p.active=1 AND p.tactic_hold_until IS NULL
                     AND p.availability_version=?2 AND p.schedule_version=?3 AND (c.version,c.generation)=(?4,?5))",
                (&offer.card,offer.availability,offer.schedule,&offer.version,offer.generation),|r| r.get(0))?;
            if !eligible { continue; }
            let Some(left)=remaining.checked_sub(offer.card.len()+std::mem::size_of::<Pending>()) else {
                cursor=previous_cursor;
                more=true;
                break 'pages;
            };
            *remaining=left;
            pending.push_back(Pending { entry: Entry { card:offer.card,kind:"tactic".into(),
                availability:offer.availability,schedule:offer.schedule,affects_kind_order:false,balance:None,
                pending_after:None,pending_accepted_at:None,obligation:None,opening_retry:None,
                recall_generation:Some(offer.generation),generation:0,ordinal:0,opening_pass:None,
                opening_prepared:None,opening_singleton:None }, after:0,review:0,intro:0 });
            added+=1;
            if added==WINDOW { more=true; break; }
        }
        if !more { break; }
    }
    if Instant::now()>=limit { more=true; }
    quantum.limit_sql(db, deadline, stop);
    scan_slot.replace(more.then(|| RecallScan {revision,day:day.to_owned(),source_generation,after:cursor}));
    Ok(more)
}

async fn read_pending(
    db: &Connection,
    day: &Day,
    openings: bool,
    tactics: bool,
    tactic_only: bool,
    focus: Option<(&super::focus::Scope, &str)>,
    remaining: &mut usize,
    route_deferred: &mut bool,
    quantum: &super::Quantum,
) -> Result<VecDeque<Pending>> {
    let exact = focus.is_some_and(|(scope, _)| scope.line.is_some());
    let (source, scope_filter, eligible_scope) = match focus {
        Some(_) if exact => (
            "json_each(?9) member CROSS JOIN queue_pending q ON q.card_id=member.value",
            "q.kind='opening' AND q.opening_focus=?8 AND",
            "1",
        ),
        Some(_) => (
            "queue_pending q INDEXED BY queue_opening_focus_pending",
            "q.opening_focus=?8 AND q.kind='opening' AND",
            "EXISTS(SELECT 1 FROM active_opening_position c WHERE (c.repertoire_id,c.color,c.id)=(?9,?10,q.card_id))",
        ),
        None if tactic_only => (
            "queue_pending q INDEXED BY queue_tactic_pending_order",
            "q.kind='tactic' AND",
            "1",
        ),
        None => ("queue_pending q INDEXED BY queue_pending_order", "", "1"),
    };
    let sql = format!(
        "WITH page AS MATERIALIZED (
           SELECT q.card_id,q.kind,q.availability,q.available_after,q.accepted_at,q.obligation,q.immediate
           FROM {source} WHERE {scope_filter} (q.available_after,q.accepted_at,q.card_id)>(?11,?12,?13)
           ORDER BY q.available_after,q.accepted_at,q.card_id LIMIT ?7
         )
         SELECT q.card_id,q.kind,p.availability_version,p.schedule_version,q.available_after,
          q.available_after>=0 AND NOT q.immediate AND EXISTS(SELECT 1 FROM daily_due d WHERE d.day=?1 AND d.generation=?2 AND d.card_id=q.card_id),
          q.available_after>=0 AND NOT q.immediate AND EXISTS(SELECT 1 FROM daily_new n WHERE n.day=?1 AND n.kind=q.kind
            AND n.generation=CASE q.kind WHEN 'opening' THEN ?3 ELSE ?4 END
            AND CASE q.kind WHEN 'opening' THEN ?5 ELSE ?6 END
            AND n.committed=0 AND n.waiting=0 AND n.card_id=q.card_id AND p.tactic_source IS NULL),
          q.accepted_at,q.obligation,
          q.available_after>=0 AND NOT q.immediate AND (p.tactic_source IS NULL OR p.due_at IS NOT NULL),
          coalesce(({eligible_scope}) AND p.active=1 AND p.availability_version=q.availability
           AND (p.kind<>'tactic' OR p.tactic_source IS NOT 'captured' OR p.capture_base_enabled=1)
           AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
           AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1)),0),p.kind='opening' AND EXISTS(
                    SELECT 1 FROM study_order_route_defer excluded WHERE
                    (excluded.day,excluded.card,excluded.availability,excluded.schedule,excluded.authoring)
                    =(?1,p.card_id,p.availability_version,p.schedule_version,(SELECT authoring FROM daily_clock))),p.kind='opening' AND EXISTS(
                    SELECT 1 FROM study_order_retry_defer parked WHERE
                    (parked.day,parked.card,parked.availability,parked.schedule,parked.authoring,parked.epoch)
                    =(?1,p.card_id,p.availability_version,p.schedule_version,
                       (SELECT authoring FROM daily_clock),(SELECT epoch FROM study_order_retry_state)))
         FROM page q LEFT JOIN prepared_queue p ON p.card_id=q.card_id
         ORDER BY q.available_after,q.accepted_at,q.card_id",
    );
    let mut pending_stmt = db.prepare_cached(&sql)?;
    let (request, repertoire_or_cards, color) = if let Some((scope, focused_cards)) = focus {
        let request = super::focus::active_request(db, &day.key)?.context(Preparing)?;
        let selector = if exact { focused_cards } else { &scope.repertoire };
        (request, selector, scope.color.as_str())
    } else {
        (String::new(), "", "")
    };
    let mut pending = VecDeque::new();
    let mut after = (i64::MIN, i64::MIN, String::new());
    while pending.len() <= WINDOW {
        quantum.checkpoint().await;
        let mut rows = pending_stmt.query(rusqlite::params![
            &day.key, day.due_head, day.opening_head, day.tactic_head, openings, tactics,
            super::BATCH, &request, &repertoire_or_cards, color, after.0, after.1, &after.2,
        ])?;
        let mut scanned = 0;
        while let Some(value) = rows.next()? {
            after = (value.get(4)?, value.get(7)?, value.get(0)?);
            scanned += 1;
            if !value.get::<_, bool>(10)? {
                continue;
            }
            if value.get::<_, Option<bool>>(11)?.unwrap_or_default() {
                *route_deferred = true;
                continue;
            }
            if value.get::<_, Option<bool>>(12)?.unwrap_or_default() {
                continue;
            }
            charge_capture(value, remaining)?;
            let mut entry = row(value)?;
            entry.pending_after = value.get(4)?;
            entry.pending_accepted_at = value.get(7)?;
            entry.obligation = value.get(8)?;
            entry.affects_kind_order = value.get(9)?;
            pending.push_back(Pending {
                entry,
                after: value.get(4)?,
                review: value.get(5)?,
                intro: value.get(6)?,
            });
            if pending.len() > WINDOW {
                break;
            }
        }
        if scanned < super::BATCH {
            break;
        }
    }
    Ok(pending)
}

impl Input {
    fn pop_pending(&mut self) -> Option<Entry> {
        self.pending.pop_front().map(|pending| {
            self.reviews -= pending.review;
            self.introductions -= pending.intro;
            pending.entry
        })
    }

    fn choose(&mut self, selected: i64) -> Option<Entry> {
        if self.focus.is_some() {
            if self
                .pending
                .front()
                .is_some_and(|pending| pending.after <= selected)
            {
                return self.pop_pending();
            }
            if let Some(entry) = self.intro[0].pop_front() {
                self.introductions -= 1;
                return Some(entry);
            }
            return self.exhausted_choice();
        }
        if self
            .pending
            .front()
            .is_some_and(|pending| pending.after <= selected)
        {
            return self.pop_pending();
        }
        let (preferred, balance) = if self.lanes_ready {
            daily_plan::mix(&self.key, self.balance, self.reviews, self.introductions)
        } else {
            (Group::Review, self.balance)
        };
        let first = usize::from(self.last.as_deref() == Some("opening"));
        for group in [preferred, preferred.other()] {
            let (lanes, count) = match group {
                Group::Review => (&mut self.review, &mut self.reviews),
                Group::Introduction => (&mut self.intro, &mut self.introductions),
            };
            for kind in [first, 1 - first] {
                if let Some(mut entry) = lanes[kind].pop_front() {
                    *count -= 1;
                    if self.lanes_ready {
                        self.balance = if group == preferred { balance } else { 0 };
                        entry.balance = Some(self.balance);
                    }
                    return Some(entry);
                }
            }
        }
        if let Some(entry) = self.immediate.pop_front() {
            return Some(entry);
        }
        // Only a complete basis can shorten an outstanding repeat's spacing.
        self.exhausted_choice()
    }

    fn exhausted_choice(&mut self) -> Option<Entry> {
        self.lanes_ready.then(|| self.pop_pending()).flatten()
    }

    async fn build_ready(
        &mut self,
        db: &Connection,
        deadline: Instant,
        stop: Option<&tokio::sync::watch::Receiver<bool>>,
        quantum: &super::Quantum,
    ) -> (Vec<Entry>, bool, bool) {
        if self.focus_unavailable {
            return (Vec::new(), false, true);
        }
        let group_deadline = deadline
            .checked_sub(ORDER_FINISH_BUDGET)
            .unwrap_or(deadline)
            .min(self.focus_deadline.unwrap_or(deadline));
        quantum.limit_sql(db, group_deadline, stop);
        let stopped = || Instant::now() >= group_deadline || stop.is_some_and(|stop| *stop.borrow());
        if let Some(pending) = self.pending.front() {
            self.retained.truncate(pending.after.saturating_sub(self.selected).max(0) as usize);
        }
        let retained: HashSet<_> = self.retained.iter().map(|(entry, _)| entry.card.as_str()).collect();
        let mut witnesses = HashMap::new();
        let mut unavailable = self.route_deferred;
        let mut logged = false;
        let mut unwitnessed = std::collections::HashSet::new();
        // Retry witnesses are optional until proved. An unavailable route
        // cannot remove another authored occurrence of the same card.
        let retry_start = Instant::now();
        let retry_deadline = (retry_start + OPENING_REFILL_BUDGET)
            .min(group_deadline.checked_sub(OPENING_REFILL_BUDGET).unwrap_or(retry_start));
        let mut waiting = HashSet::new();
        let candidates = self.pending.iter().map(|pending| &pending.entry)
            .chain(self.review[0].iter())
            .chain(self.intro[0].iter())
            .filter(|entry| entry.kind == "opening" && !retained.contains(entry.card.as_str()));
        for entry in candidates {
            if witnesses.contains_key(&entry.card) || unwitnessed.contains(&entry.card) {
                continue;
            }
            let retry = entry.opening_retry.is_some();
            let witness_deadline = if retry { retry_deadline } else { group_deadline };
            let witness = if stopped() || Instant::now() >= witness_deadline {
                None
            } else {
                let mut work = std::pin::pin!(super::opening_pass::prepare_one(
                    db, &self.day, self.focus.as_ref(), entry, &mut self.remaining,
                    witness_deadline, quantum,
                ));
                poll_fn(|context| {
                    if stopped() || Instant::now() >= witness_deadline {
                        return Poll::Ready(None);
                    }
                    work.as_mut().poll(context).map(Some)
                }).await
            };
            match witness {
                Some(Ok(Some(witness))) => { witnesses.insert(entry.card.clone(), witness); }
                unavailable if retry => {
                    if !matches!(unavailable, Some(Ok(None))) {
                        self.retry_scan_pending = true;
                        if let Some(scan) = quantum.opening_retry_scan.borrow_mut().as_mut() {
                            scan.revisit = true;
                        }
                    }
                }
                Some(Err(error)) if error.is::<opening_pass::WaitingForOpeningRetry>() => {
                    if waiting.insert(entry.card.clone()) && self.focus.is_none()
                        && self.paused_witnesses.len() < DEFER_BATCH
                    {
                        self.paused_witnesses.push((entry.card.clone(), entry.availability, entry.schedule));
                    }
                }
                unavailable => {
                    if let Some(Err(error)) = unavailable.as_ref()
                        && !logged && !error.is::<Preparing>() && !super::interrupted(error)
                    {
                        eprintln!("Daily Study opening route witness: {error:#}");
                        logged = true;
                    }
                    if matches!(unavailable, Some(Ok(None))) {
                        if self.focus.is_none() && self.missing_witnesses.len() < DEFER_BATCH {
                            self.missing_witnesses.push((entry.card.clone(), entry.availability, entry.schedule));
                        }
                    } else {
                        self.transient_witness_failure = true;
                    }
                    unwitnessed.insert(entry.card.clone());
                }
            }
        }

        #[cfg(test)]
        if self.focus.is_some() && !witnesses.is_empty() {
            let mut work = std::pin::pin!(super::delay_grouped_focus_for_test(quantum));
            let complete = poll_fn(|context| {
                if stopped() {
                    return Poll::Ready(false);
                }
                work.as_mut().poll(context).map(|()| true)
            }).await;
            if !complete {
                witnesses.clear();
                self.transient_witness_failure = true;
            }
        }
        if witnesses.values().any(opening_pass::Witness::retry_anchor) {
            // Keep this proven offer published until it is consumed. Only a
            // window without a witness may advance past its SQL candidates.
            quantum.opening_retry_scan.replace(None);
            self.retry_scan_pending = false;
        }
        for lane in [&mut self.review[0], &mut self.intro[0]] {
            lane.retain(|entry| {
                if retained.contains(entry.card.as_str()) {
                    return false;
                }
                let witness = witnesses.get(&entry.card);
                unavailable |= witness.is_none() && !waiting.contains(&entry.card);
                witness.is_some_and(|witness| !witness.retry_anchor())
            });
        }
        self.pending.retain(|pending| {
            let entry = &pending.entry;
            if entry.kind != "opening" {
                return true;
            }
            let witness = witnesses.get(&entry.card);
            unavailable |= entry.opening_retry.is_none() && witness.is_none() && !waiting.contains(&entry.card);
            witness.is_some_and(|witness| witness.member.opening_retry == entry.opening_retry)
        });
        self.lanes_ready &= !unavailable;
        let grouping = (Instant::now() + OPENING_GROUP_BUDGET).min(group_deadline);
        let alternate_deadline = grouping.min(Instant::now() + OPENING_GROUP_BUDGET / 2);
        quantum.limit_sql(db, alternate_deadline, stop);
        let alternates = if self.lanes_ready && self.focus.as_ref().is_none_or(|scope| scope.line.is_none()) {
            opening_pass::alternate_routes(
                db,
                self.review[0].iter().chain(&self.intro[0]).map(|entry| entry.card.as_str()),
                &witnesses, &mut self.remaining, alternate_deadline, quantum,
            ).await.unwrap_or_default()
        } else {
            Vec::new()
        };
        quantum.limit_sql(db, grouping, stop);
        let (entries, complete, failed) =
            self.build_prepared(witnesses, &alternates, grouping, quantum).await;
        quantum.limit_sql(db, deadline, stop);
        (entries, complete && !self.retry_scan_pending && self.paused_witnesses.is_empty(),
         unavailable || failed)
    }

    async fn build_prepared(
        &mut self,
        mut witnesses: HashMap<String, opening_pass::Witness>,
        alternates: &[opening_pass::RouteContent],
        grouping: Instant,
        quantum: &super::Quantum,
    ) -> (Vec<Entry>, bool, bool) {
        let mut entries = Vec::with_capacity(WINDOW);
        let mut unavailable = false;
        for (mut entry, member) in std::mem::take(&mut self.retained) {
            if self.lanes_ready && self.focus.is_none() {
                self.balance = daily_plan::opening_pass_balance(
                    self.balance, self.reviews, self.introductions, member.introduction,
                );
                entry.balance = Some(self.balance);
            } else {
                entry.balance = None;
            }
            self.last = Some("opening".to_owned());
            self.reviews -= i64::from(!member.introduction);
            self.introductions -= i64::from(member.introduction);
            entries.push(entry);
        }
        let mut inserted_captures = 0;
        while entries.len() < WINDOW {
            let selected = self.selected + entries.len() as i64 - inserted_captures;
            let before = (self.balance, self.reviews, self.introductions);
            let Some(mut entry) = self.choose(selected) else {
                return (entries, self.lanes_ready && !unavailable, unavailable);
            };
            if entry.kind == "opening" {
                let limit = (WINDOW - entries.len()).min(opening_pass::MAX_GROUP_MEMBERS);
                let witness = &witnesses[&entry.card];
                let limit = self.pending.front().filter(|_| !witness.retry_anchor()).map_or(limit, |pending| {
                    limit.min(pending.after.saturating_sub(selected).max(0) as usize)
                });
                if limit > 1 && (entry.pending_after.is_none() || witness.retry_anchor())
                    && Instant::now() < grouping
                {
                    let anchor = &witness.member;
                    let ready: HashSet<_> = self.review[0].iter().chain(&self.intro[0])
                        .filter(|candidate| {
                            let member = &witnesses[&candidate.card].member;
                            member.pending_after.is_none()
                                && (self.lanes_ready || member.introduction == anchor.introduction)
                        })
                        .chain(self.pending.iter().filter(|pending|
                            witness.retry_anchor() && pending.after <= selected
                                && witnesses.get(&pending.entry.card).is_some_and(|next| next.blocked_suffix())
                        ).map(|pending| &pending.entry))
                        .map(|candidate| candidate.card.as_str())
                        .chain(std::iter::once(entry.card.as_str())).collect();
                    if let Ok(Some(group)) = opening_pass::connect(
                        &entry.card, &ready, &witnesses, alternates, limit, grouping, quantum,
                    ).await
                        && let Some(rows) = self.take_group(
                            group, &entry, &witnesses, before, selected, async || {
                                if Instant::now() >= grouping {
                                    return None;
                                }
                                quantum.checkpoint().await;
                                (Instant::now() < grouping).then_some(())
                            },
                        ).await
                    {
                        for row in &rows {
                            witnesses.remove(&row.card);
                        }
                        entries.extend(rows);
                        self.last = Some("opening".to_owned());
                        continue;
                    }
                }
                let Some(witness) = witnesses.remove(&entry.card) else {
                    unavailable = true;
                    self.lanes_ready = false;
                    continue;
                };
                if witness.blocked_suffix() {
                    continue;
                }
                quantum.checkpoint().await;
                match witness.into_single(entry.balance, selected).encode() {
                    Ok((pass, prepared)) => {
                        entry.opening_pass = Some(pass);
                        entry.opening_prepared = Some(prepared);
                    }
                    Err(_) => {
                        unavailable = true;
                        self.lanes_ready = false;
                        continue;
                    }
                }
            }
            if entry.affects_kind_order {
                self.last = Some(entry.kind.clone());
            }
            if crate::queue_store::is_capture_priority(entry.pending_after) {
                inserted_captures += 1;
            }
            entries.push(entry);
        }
        (entries, false, unavailable)
    }

    async fn take_group(
        &mut self,
        mut group: opening_pass::Payload,
        anchor: &Entry,
        witnesses: &HashMap<String, opening_pass::Witness>,
        (mut balance, mut reviews, mut introductions): (i64, i64, i64),
        selected: i64,
        mut within_budget: impl AsyncFnMut() -> Option<()>,
    ) -> Option<Vec<Entry>> {
        // Construct the entire group and its separately prepared first move
        // before changing the inventory. A bounded failure leaves the anchor.
        let mut rows = Vec::with_capacity(group.pass.members.len());
        let mut fallback_overhead = 0;
        for (index, member) in group.pass.members.iter().enumerate() {
            within_budget().await?;
            let lane = if member.introduction { &self.intro[0] } else { &self.review[0] };
            let mut row = if member.card == anchor.card {
                anchor.clone()
            } else if member.pending_after.is_some() {
                self.pending.iter().find(|pending| member.matches(&pending.entry))?.entry.clone()
            } else {
                lane.iter().find(|entry| member.matches(entry))?.clone()
            };
            if self.lanes_ready && self.focus.is_none() {
                balance = daily_plan::opening_pass_balance(balance, reviews, introductions, member.introduction);
                row.balance = Some(balance);
            } else {
                row.balance = None;
            }
            if !witnesses[&member.card].retry_anchor() {
                reviews -= i64::from(!member.introduction);
                introductions -= i64::from(member.introduction);
            }
            group.pass.balances[index] = row.balance;
            within_budget().await?;
            let witness = witnesses.get(&member.card)?.clone().into_single(row.balance, selected + index as i64);
            let encoded = witness.encode().ok()?;
            within_budget().await?;
            if index == 0 {
                let fallback = serde_json::to_string(&encoded).ok()?;
                within_budget().await?;
                fallback_overhead = fallback.len().saturating_sub(encoded.0.len() + encoded.1.len());
                row.opening_singleton = Some(fallback);
            } else {
                let (pass, prepared) = encoded;
                row.opening_pass = Some(pass);
                row.opening_prepared = Some(prepared);
            }
            rows.push(row);
        }
        within_budget().await?;
        let (pass, prepared) = group.encode().ok()?;
        within_budget().await?;
        let first = rows.first_mut()?;
        // The compiler already metered the singleton. Account for the new
        // group payload and the wrapper around that original offer.
        let remaining = self.remaining.checked_sub(pass.len() + prepared.len() + fallback_overhead)?;
        if first.opening_singleton.as_ref()?.len() > 1_310_720 {
            return None;
        }
        first.opening_pass = Some(pass);
        first.opening_prepared = Some(prepared);
        within_budget().await?;
        for member in group.pass.members.iter().filter(|member| member.card != anchor.card) {
            if member.pending_after.is_some() {
                let index = self.pending.iter().position(|pending| member.matches(&pending.entry))
                    .expect("group members were looked up before consuming any lane entry");
                self.pending.remove(index);
            } else {
                let lane = if member.introduction { &mut self.intro[0] } else { &mut self.review[0] };
                let index = lane.iter().position(|entry| member.matches(entry))
                    .expect("group members were looked up before consuming any lane entry");
                lane.remove(index);
            }
        }
        (self.balance, self.reviews, self.introductions, self.remaining) =
            (balance, reviews, introductions, remaining);
        Some(rows)
    }

    #[cfg(test)]
    fn build(&mut self) -> (Vec<Entry>, bool) {
        let mut entries = Vec::with_capacity(WINDOW);
        let mut selected = self.selected;
        while entries.len() < WINDOW {
            let Some(entry) = self.choose(selected) else {
                return (entries, self.lanes_ready);
            };
            if entry.affects_kind_order {
                self.last = Some(entry.kind.clone());
            }
            if !crate::queue_store::is_capture_priority(entry.pending_after) {
                selected += 1;
            }
            entries.push(entry);
        }
        (entries, false)
    }
}

#[derive(Default)]
struct WitnessRecovery {
    authoring: Option<i64>,
    missing: Vec<(String, i64, i64)>,
    paused: Vec<(String, i64, i64)>,
    pause_epoch: Option<i64>,
    retry_scan_pending: bool,
}

impl WitnessRecovery {
    fn capture(db: &Connection, input: &mut Input) -> Result<Self> {
        let missing = std::mem::take(&mut input.missing_witnesses);
        let paused = std::mem::take(&mut input.paused_witnesses);
        let authoring = if missing.is_empty() && paused.is_empty() {
            None
        } else {
            Some(db.query_row("SELECT authoring FROM daily_clock WHERE singleton=1", [], |r| r.get(0))?)
        };
        let pause_epoch = if paused.is_empty() {
            None
        } else {
            Some(db.query_row("SELECT epoch FROM study_order_retry_state WHERE singleton=1", [], |r| r.get(0))?)
        };
        Ok(Self { authoring, missing, paused, pause_epoch, retry_scan_pending: input.retry_scan_pending })
    }

    /// Record only the still-current authored input, after the order activation
    /// checks and within its transaction. A real insert requests another
    /// background capture even while the published order has other work.
    fn apply(&self, db: &Connection, key: &str) -> Result<()> {
        let mut inserted = 0;
        if let Some(authoring) = self.authoring {
            for (card, availability, schedule) in &self.missing {
                inserted += db.execute(
                    "INSERT OR IGNORE INTO study_order_route_defer(day,card,availability,schedule,authoring)
                     SELECT ?1,?2,?3,?4,?5 FROM daily_clock WHERE singleton=1 AND authoring=?5",
                    (key, card, availability, schedule, authoring),
                )?;
            }
        }
        if let Some((authoring, epoch)) = self.authoring.zip(self.pause_epoch) {
            for (card, availability, schedule) in &self.paused {
                inserted += db.execute(
                    "INSERT INTO study_order_retry_defer(day,card,availability,schedule,authoring,epoch)
                     SELECT ?1,?2,?3,?4,?5,?6
                     FROM daily_clock c CROSS JOIN study_order_retry_state s
                     WHERE c.singleton=1 AND s.singleton=1 AND c.authoring=?5 AND s.epoch=?6
                     ON CONFLICT(day,card) DO UPDATE SET availability=excluded.availability,schedule=excluded.schedule,
                       authoring=excluded.authoring,epoch=excluded.epoch
                     WHERE (availability,schedule,authoring,epoch)
                          IS NOT (excluded.availability,excluded.schedule,excluded.authoring,excluded.epoch)",
                    (key, card, availability, schedule, authoring, epoch),
                )?;
            }
        }
        if inserted > 0 || self.retry_scan_pending {
            db.execute(
                "INSERT INTO study_order_witness_progress(singleton,generation)
                 SELECT 1,head FROM study_order_state WHERE singleton=1
                 ON CONFLICT(singleton) DO UPDATE SET generation=excluded.generation",
                [],
            )?;
        } else {
            db.execute("DELETE FROM study_order_witness_progress WHERE singleton=1", [])?;
        }
        Ok(())
    }
}

fn needs_plan(db: &Connection, key: &str) -> Result<bool> {
    Ok(db.prepare_cached(
        "SELECT head IS NULL OR day IS NOT ?1 OR basis IS NOT revision OR grouped_ready=0
             OR authored_prefix_ready=0
             OR EXISTS(SELECT 1 FROM study_order_witness_progress w WHERE w.singleton=1 AND w.generation=head)
             OR (complete=0 AND ((cursor>0 AND size-cursor<=?2)
                 OR (size=0 AND opening_unavailable=1)))
         FROM study_order_state WHERE singleton=1",
    )?.query_row(
        (key, REFILL_THRESHOLD),
        |row| row.get(0),
    )?)
}

fn reserve(
    db: &Connection,
    key: &str,
    replace_lane: bool,
    forecast: bool,
) -> Result<Option<(i64, i64)>> {
    reserve_stage(db, key, replace_lane, if forecast { Stage::Forecast } else { Stage::Required })
}

#[derive(Clone, Copy)]
enum Stage { Required, Forecast, Rebuild }

fn reserve_stage(
    db: &Connection,
    key: &str,
    force: bool,
    stage: Stage,
) -> Result<Option<(i64, i64)>> {
    if matches!(stage, Stage::Rebuild) {
        return Ok(db.query_row(
            "UPDATE study_order_state SET generation=generation+1,captured_revision=revision,rebuild_stage=generation+1
             WHERE singleton=1 AND (SELECT current_day FROM daily_clock)=?1
             RETURNING generation,revision",
            [key], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?);
    }
    let forecast = matches!(stage, Stage::Forecast);
    Ok(db
        .query_row(
            "UPDATE study_order_state
         SET generation=generation+1,captured_revision=revision,
           required_stage=CASE WHEN ?3 THEN required_stage ELSE generation+1 END,
           forecast_stage=CASE WHEN ?3 THEN generation+1 ELSE forecast_stage END
         WHERE singleton=1
           AND (SELECT current_day FROM daily_clock)=?1
           AND (?2 OR head IS NULL OR day IS NOT ?1 OR basis IS NOT revision OR grouped_ready=0
              OR authored_prefix_ready=0
              OR EXISTS(SELECT 1 FROM study_order_witness_progress w WHERE w.singleton=1 AND w.generation=head)
              OR (complete=0 AND ((cursor>0 AND size-cursor<=?4)
                  OR (size=0 AND opening_unavailable=1))))
         RETURNING generation,revision",
            (key, force, forecast, REFILL_THRESHOLD),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

fn stage(db: &mut Connection, generation: i64, entries: &[Entry]) -> Result<()> {
    let tx = db.transaction()?;
    insert_entries(&tx, generation, entries)?;
    tx.commit()?;
    Ok(())
}

fn insert_capture_recall_window(db: &Connection, generation: i64, entries: &[Entry]) -> Result<()> {
    ensure!(entries.len() <= WINDOW, "Captured recall window exceeds its limit");
    for (ordinal, entry) in entries.iter().enumerate() {
        db.execute(
            "INSERT INTO queue_capture_recall_window(generation,ordinal,card,availability,schedule,recall_generation,pending_after,pending_accepted_at,obligation,affects_kind_order)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            (generation, ordinal as i64, &entry.card, entry.availability, entry.schedule, entry.recall_generation, entry.pending_after, entry.pending_accepted_at, entry.obligation, entry.affects_kind_order),
        )?;
    }
    Ok(())
}

#[cfg(test)]
fn stage_with_capture(db: &mut Connection, generation: i64, entries: &[Entry], captures: &[Entry], scan_pending: bool, source_generation: i64, capture_next_due: Option<i64>, games: &[crate::game_source_capture::Candidate], games_pending: bool, game_next_due: Option<i64>) -> Result<()> {
    let tx = db.transaction()?;
    insert_entries(&tx, generation, entries)?;
    tx.commit()?;
    let tx = db.transaction()?;
    insert_capture_recall_window(&tx, generation, captures)?;
    tx.execute("INSERT INTO queue_capture_recall_window_stage VALUES(?1,?2,?3,?4)", (generation,scan_pending,source_generation,capture_next_due))?;
    tx.commit()?;
    let tx = db.transaction()?;
    ensure!(games.len()<=2, "Games source window exceeds its bound");
    for (ordinal, game) in games.iter().enumerate() {
        tx.execute("INSERT INTO queue_games_window VALUES(?1,?2,?3,?4,?5,?6)",
            (generation, ordinal as i64, &game.card, game.availability, game.schedule, game.due))?;
    }
    tx.execute("INSERT INTO queue_games_window_stage VALUES(?1,?2,?3)", (generation,games_pending,game_next_due))?;
    tx.commit()?;
    Ok(())
}

fn insert_entries(tx: &Connection, generation: i64, entries: &[Entry]) -> Result<()> {
    ensure!(entries.len() <= WINDOW, "Prepared order exceeds its window");
    for (ordinal, entry) in entries.iter().enumerate() {
        insert_entry(tx, generation, ordinal as i64, entry)?;
    }
    Ok(())
}

pub(super) fn insert_entry(tx: &Connection, generation: i64, ordinal: i64, entry: &Entry) -> Result<()> {
    let mut insert = tx.prepare_cached(
        "INSERT INTO study_order_entry(generation,ordinal,card,kind,availability,schedule,balance,pending_after,
            pending_accepted_at,obligation,opening_pass,affects_kind_order,opening_prepared,opening_singleton,recall_generation)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
    )?;
    insert.execute(params![
            generation,
            ordinal,
            entry.card,
            entry.kind,
            entry.availability,
            entry.schedule,
            entry.balance,
            entry.pending_after,
            entry.pending_accepted_at,
            entry.obligation,
            entry.opening_pass,
            entry.affects_kind_order,
            entry.opening_prepared,
            entry.opening_singleton,
            entry.recall_generation,
    ])?;
    Ok(())
}

fn publish(
    db: &Connection,
    generation: i64,
    revision: i64,
    selected: i64,
    key: &str,
    size: usize,
    complete: bool,
    opening_unavailable: bool,
) -> Result<bool> {
    publish_with_stage(
        db, generation, revision, selected, key, size, complete, opening_unavailable, false,
    )
}

fn publish_with_stage(
    db: &Connection,
    generation: i64,
    revision: i64,
    selected: i64,
    key: &str,
    size: usize,
    complete: bool,
    opening_unavailable: bool,
    manual: bool,
) -> Result<bool> {
    let claim = if manual { "rebuild_stage IS ?1" } else { "(required_stage IS ?1 OR forecast_stage IS ?1)" };
    let published = db.execute(
        &format!("UPDATE study_order_state SET head=?1,basis=?2,day=?3,cursor=0,size=?4,complete=?5,
             opening_unavailable=?7,grouped_ready=1,authored_prefix_ready=1
         WHERE singleton=1 AND {claim} AND revision=?2
         AND (SELECT current_day FROM daily_clock)=?3
         AND (SELECT selected FROM queue_state WHERE singleton=1)=?6
         AND (SELECT count(*) FROM study_order_entry WHERE generation=?1)=?4"),
        params![
            generation,
            revision,
            key,
            size,
            complete,
            selected,
            opening_unavailable
        ],
    )? == 1;
    Ok(published)
}

pub(super) fn prune(db: &Connection) -> Result<()> {
    let pruned = db.execute(
        "DELETE FROM study_order_entry WHERE (generation,ordinal) IN (
           SELECT generation,ordinal FROM study_order_entry
           WHERE generation < (SELECT generation FROM study_order_state)
             AND generation IS NOT (SELECT head FROM study_order_state)
             AND generation IS NOT (SELECT required_stage FROM study_order_state)
             AND generation IS NOT (SELECT forecast_stage FROM study_order_state)
             AND generation IS NOT (SELECT rebuild_stage FROM study_order_state)
           ORDER BY generation,ordinal LIMIT ?1)",
        [WINDOW],
    )?;
    let capture_pruned = db.execute(
        "DELETE FROM queue_capture_recall_window WHERE (generation,ordinal) IN (
           SELECT generation,ordinal FROM queue_capture_recall_window
           WHERE generation < (SELECT generation FROM study_order_state)
             AND generation IS NOT (SELECT head FROM queue_capture_recall_window_state)
             AND generation IS NOT (SELECT required_stage FROM study_order_state)
             AND generation IS NOT (SELECT forecast_stage FROM study_order_state)
             AND generation IS NOT (SELECT rebuild_stage FROM study_order_state)
             AND generation IS NOT (SELECT stage_generation FROM queue_capture_recall_window_state)
           ORDER BY generation,ordinal LIMIT ?1)", [WINDOW - pruned],
    )?;
    db.execute(
        "DELETE FROM queue_capture_recall_window_stage WHERE generation IN (
           SELECT generation FROM queue_capture_recall_window_stage
           WHERE generation < (SELECT generation FROM study_order_state)
             AND generation IS NOT (SELECT head FROM queue_capture_recall_window_state)
             AND generation IS NOT (SELECT required_stage FROM study_order_state)
             AND generation IS NOT (SELECT forecast_stage FROM study_order_state)
             AND generation IS NOT (SELECT rebuild_stage FROM study_order_state)
             AND generation IS NOT (SELECT stage_generation FROM queue_capture_recall_window_state)
           ORDER BY generation LIMIT ?1)", [WINDOW - pruned - capture_pruned],
    )?;
    Ok(())
}

/// Reclaim old source rows independently of the mixed-order write budget.
pub(super) fn prune_sources(db: &Connection) -> Result<()> {
    for (table, head_table) in [
        ("queue_capture_recall_window", "queue_capture_recall_window_state"),
        ("queue_games_window", "queue_games_window_state"),
    ] {
        db.execute(&format!("DELETE FROM {table} WHERE (generation,ordinal) IN (
            SELECT generation,ordinal FROM {table} WHERE generation IS NOT (SELECT head FROM {head_table})
              AND generation IS NOT (SELECT stage_generation FROM {head_table})
            ORDER BY generation,ordinal LIMIT 16)"), [])?;
    }
    for (table, head_table) in [
        ("queue_capture_recall_window_stage", "queue_capture_recall_window_state"),
        ("queue_games_window_stage", "queue_games_window_state"),
    ] {
        db.execute(&format!("DELETE FROM {table} WHERE generation IN (
            SELECT generation FROM {table} WHERE generation IS NOT (SELECT head FROM {head_table})
              AND generation IS NOT (SELECT stage_generation FROM {head_table})
            ORDER BY generation LIMIT 16)"), [])?;
    }
    Ok(())
}

pub(super) fn prune_deferred(db: &Connection, key: &str) -> Result<()> {
    let pruned = db.execute(
        "DELETE FROM study_order_route_defer
         WHERE (day,card,availability,schedule,authoring) IN (
             SELECT day,card,availability,schedule,authoring FROM study_order_route_defer
             WHERE day<?1 ORDER BY day,card,availability,schedule,authoring LIMIT ?2
         )",
        (key, WINDOW),
    )?;
    db.execute(
        "DELETE FROM study_order_retry_defer WHERE (day,card) IN (
             SELECT day,card FROM study_order_retry_defer
             WHERE day<?1 ORDER BY day,card LIMIT ?2)",
        (key, WINDOW - pruned),
    )?;
    Ok(())
}

/// Prepare source-specific heads without changing the mixed Study head.
pub(super) async fn prepare_capture_source(
    db: &Connection, preparation: Preparation<'_>, key: &str, now: i64,
    read_deadline: Instant, deadline: Instant, quantum: &super::Quantum,
) -> Result<bool> {
    let current: Option<(i64,i64,bool)> = db.query_row(
        "SELECT o.revision,c.change_generation,
          (c.head IS NULL OR c.day IS NOT ?1 OR c.basis IS NOT o.revision OR c.change_generation<>c.published_generation
           OR (c.scan_pending=1 AND c.cursor=c.size) OR coalesce(c.next_due<=?2,0))
         FROM study_order_state o CROSS JOIN queue_capture_recall_window_state c
         WHERE o.singleton=1 AND o.head IS NOT NULL AND o.day=?1 AND o.basis=o.revision
           AND c.singleton=1",
        (key,now), |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional()?;
    let Some((revision,source_generation,true)) = current else { return Ok(false) };
    let reserve_key = key.to_owned();
    let Some(generation) = preparation.write_resumable(deadline, move |db| {
        Ok(db.query_row(
            "UPDATE queue_capture_recall_window_state SET next_generation=next_generation-1,
              stage_generation=next_generation-1 WHERE singleton=1
              AND change_generation=?1 AND EXISTS(SELECT 1 FROM study_order_state
                WHERE singleton=1 AND day=?2 AND basis=revision AND revision=?3 AND head IS NOT NULL)
              RETURNING stage_generation",
            (source_generation,&reserve_key,revision), |row| row.get::<_,i64>(0),
        ).optional()?)
    }).await? else { return Ok(false) };
    let tx = db.unchecked_transaction()?;
    let mut remaining = super::CAPTURE_BYTES;
    let (captures,scan_pending,capture_next_due,mixed_recall) = {
        let (mut captures,ordinary,capture_next_due) = capture_base_window(&tx,&mut remaining,now)?;
        let mut pending = VecDeque::new();
        let scan_pending = add_recall_offers(&tx,key,revision,Some(source_generation),&mut pending,&mut remaining,
            read_deadline,preparation.shutdown(),quantum).await?;
        let mixed_recall = pending.front().map(|item| item.entry.clone());
        captures.extend(pending.into_iter().map(|item|item.entry));
        captures.extend(ordinary);
        // A single source head is enough: consuming it dirties only this
        // source and the background lane prepares its successor.
        captures.truncate(1);
        (captures,scan_pending,capture_next_due,mixed_recall)
    };
    tx.commit()?;
    preparation.write_resumable(deadline, move |db| {
        let tx=db.transaction()?;
        insert_capture_recall_window(&tx,generation,&captures)?;
        tx.execute("INSERT INTO queue_capture_recall_window_stage VALUES(?1,?2,?3,?4)",
            (generation,scan_pending,source_generation,capture_next_due))?;
        tx.commit()?; Ok(())
    }).await?;
    let key=key.to_owned();
    preparation.write_resumable(deadline, move |db| {
        let tx=db.transaction()?;
        let compatible: bool=tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM study_order_state o CROSS JOIN queue_capture_recall_window_state c
              WHERE o.singleton=1 AND o.head IS NOT NULL AND o.day=?1 AND o.basis=o.revision AND o.revision=?2
                AND c.singleton=1 AND c.stage_generation=?3 AND c.change_generation=?4)",
            (&key,revision,generation,source_generation), |row|row.get(0),
        )?;
        if !compatible { return Ok(false); }
        let mixed_head: i64 = tx.query_row("SELECT head FROM study_order_state WHERE singleton=1", [], |row| row.get(0))?;
        tx.execute("DELETE FROM study_order_entry WHERE generation=?1 AND ordinal=?2", (mixed_head,RECALL_ORDINAL))?;
        if let Some(entry) = mixed_recall.as_ref() { insert_entry(&tx,mixed_head,RECALL_ORDINAL,entry)?; }
        tx.execute("UPDATE queue_capture_recall_window_state SET head=?1,cursor=0,
                size=(SELECT count(*) FROM queue_capture_recall_window WHERE generation=?1),basis=?2,day=?3,
                scan_pending=?4,published_generation=?5,next_due=?6 WHERE singleton=1",
                (generation,revision,&key,scan_pending,source_generation,capture_next_due))?;
        tx.execute("UPDATE queue_capture_recall_window_state SET stage_generation=NULL WHERE singleton=1", [])?;
        tx.commit()?;
        Ok(true)
    }).await
}

/// Prepare Games source without reading or writing captured-source state.
pub(super) async fn prepare_games_source(
    db:&Connection, preparation:Preparation<'_>, key:&str, now:i64,
    read_deadline:Instant, deadline:Instant, quantum:&super::Quantum,
) -> Result<bool> {
    let current:Option<(i64,i64,bool)>=db.query_row(
        "SELECT o.revision,d.personal_tactics,
         ((g.head IS NULL OR g.day IS NOT ?1 OR g.basis IS NOT o.revision OR g.source_generation IS NOT d.personal_tactics
           OR g.scan_pending=1 OR coalesce(g.next_due<=?2,0)) AND (g.scan_pending=0 OR g.retry_at<=?2))
         FROM study_order_state o CROSS JOIN queue_games_window_state g CROSS JOIN daily_clock d
         WHERE o.singleton=1 AND o.head IS NOT NULL AND o.day=?1 AND o.basis=o.revision AND g.singleton=1 AND d.singleton=1",
        (key,now),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?;
    let Some((revision,source_generation,true))=current else{return Ok(false)};
    let reserve_key=key.to_owned();
    let Some(generation)=preparation.write_resumable(deadline,move |db|Ok(db.query_row(
        "UPDATE queue_games_window_state SET next_generation=next_generation-1,stage_generation=next_generation-1
         WHERE singleton=1 AND EXISTS(SELECT 1 FROM study_order_state WHERE singleton=1 AND day=?1 AND basis=revision AND revision=?2 AND head IS NOT NULL)
          AND (SELECT personal_tactics FROM daily_clock WHERE singleton=1)=?3 RETURNING stage_generation",
        (&reserve_key,revision,source_generation),|r|r.get::<_,i64>(0)).optional()?)).await? else{return Ok(false)};
    let tx=db.unchecked_transaction()?;
    let limit=(Instant::now()+Duration::from_millis(25)).min(read_deadline);
    quantum.limit_sql(&tx,limit,preparation.shutdown());
    let captured=crate::game_source_capture::capture(&tx,key,now,limit);
    quantum.limit_sql(&tx,read_deadline,preparation.shutdown());
    tx.commit()?;
    let result=match captured { Ok(result)=>result, Err(_)=>{
        return preparation.write_resumable(deadline,move |db| {db.execute("UPDATE queue_games_window_state SET scan_pending=1,retry_at=?2,stage_generation=NULL WHERE singleton=1 AND stage_generation=?1",(generation,now+15))?; Ok(false)}).await;
    }};
    preparation.write_resumable(deadline,move |db| {let tx=db.transaction()?;
        ensure!(result.candidates.len()<=2,"Games source window exceeds its bound");
        for (ordinal,game) in result.candidates.iter().enumerate() { tx.execute("INSERT INTO queue_games_window VALUES(?1,?2,?3,?4,?5,?6)",(generation,ordinal as i64,&game.card,game.availability,game.schedule,game.due))?; }
        tx.execute("INSERT INTO queue_games_window_stage VALUES(?1,0,?2)",(generation,result.next_due))?;
        tx.commit()?; Ok(()) }).await?;
    let key=key.to_owned();
    preparation.write_resumable(deadline,move |db|Ok(db.execute(
        "UPDATE queue_games_window_state SET head=?1,cursor=0,size=(SELECT count(*) FROM queue_games_window WHERE generation=?1),
          basis=?2,day=?3,scan_pending=0,retry_at=0,next_due=(SELECT next_due FROM queue_games_window_stage WHERE generation=?1),
          source_generation=?4,stage_generation=NULL WHERE singleton=1 AND stage_generation=?1
          AND (SELECT personal_tactics FROM daily_clock WHERE singleton=1)=?4 AND EXISTS(
            SELECT 1 FROM study_order_state WHERE singleton=1 AND head IS NOT NULL AND day=?3 AND basis=revision AND revision=?2)",
        (generation,revision,&key,source_generation))?==1)).await
}

pub(super) async fn prepare(
    db: &Connection,
    preparation: Preparation<'_>,
    key: &str,
    read_deadline: Instant,
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<bool> {
    if !needs_plan(db, key)? {
        return Ok(false);
    }
    let previous_retry = quantum.empty_order_retry.get();
    if let Some(retry) = previous_retry
        && retry.next.is_none_or(|next| Instant::now() < next)
        && db.query_row(
            "SELECT day=?1 AND basis=revision AND revision=?2 AND size=0 AND opening_unavailable=1
                AND NOT EXISTS(SELECT 1 FROM study_order_witness_progress w
                               WHERE w.singleton=1 AND w.generation=head)
             FROM study_order_state WHERE singleton=1",
            (key, retry.revision),
            |row| row.get::<_, Option<bool>>(0),
        )?.unwrap_or(false)
    {
        return Ok(false);
    }
    let reserve_key = key.to_owned();
    let Some((generation, revision)) =
        preparation.write_resumable(deadline, move |db| reserve(db, &reserve_key, false, false)).await?
    else {
        return Ok(false);
    };
    let tx = db.unchecked_transaction()?;
    let input = capture_resumable(&tx, key, None, read_deadline, preparation.shutdown(), quantum).await?;
    let Some(mut input) = input.filter(|input| input.revision == revision) else {
        return Ok(false);
    };
    let (entries, complete, opening_unavailable) =
        input.build_ready(&tx, read_deadline, preparation.shutdown(), quantum).await;
    let witnesses = WitnessRecovery::capture(&tx, &mut input)?;
    tx.commit()?;
    ensure!(Instant::now() < read_deadline, Preparing);
    let size = entries.len();
    let selected = input.selected;
    preparation.write_resumable(deadline, move |db| stage(db, generation, &entries)).await?;
    let key = key.to_owned();
    let progressed = preparation.write_resumable(deadline, move |db| {
        let tx = db.transaction()?;
        let db = &tx;
        let mut published = false;
        if day_at(Utc::now().timestamp())? == key {
            let equivalent_empty = size == 0 && db.query_row(
                "SELECT head IS NOT NULL AND size=0 AND day=?1 AND basis=?2 AND revision=?2
                    AND complete=?3 AND opening_unavailable=?4
                    AND (SELECT selected FROM queue_state WHERE singleton=1)=?5
                 FROM study_order_state WHERE singleton=1",
                (&key, revision, complete, opening_unavailable, selected),
                |row| row.get::<_, Option<bool>>(0),
            )?.unwrap_or(false);
            if !equivalent_empty {
                published = publish(
                    db, generation, revision, selected, &key, size, complete, opening_unavailable,
                )?;
            }
            if published || equivalent_empty {
                witnesses.apply(db, &key)?;
            }
        }
        prune(db)?;
        tx.commit()?;
        Ok(published && (!opening_unavailable || size != 0))
    }).await?;
    quantum.empty_order_retry.set((size == 0 && opening_unavailable).then(|| {
        let retries = previous_retry.filter(|prior| prior.revision == revision)
            .map_or(0, |prior| prior.transient_retries);
        let transient_retries = retries.saturating_add(u8::from(input.transient_witness_failure));
        let continue_scan = input.transient_witness_failure && transient_retries <= EMPTY_WITNESS_ATTEMPTS;
        EmptyOrderRetry {
            revision,
            transient_retries,
            next: continue_scan.then(|| Instant::now() + EMPTY_WITNESS_RETRY),
        }
    }));
    Ok(progressed)
}

#[cfg(test)]
pub(crate) fn prepare_test(db: &mut Connection, now: i64) -> Result<()> {
    super::with_predecessor_queue_preferences(db, |db| prepare_test_order(db, now))
}

/// Deterministic source-head preparation for real consumer fixtures.
#[cfg(test)]
pub(crate) fn prepare_test_sources(db: &mut Connection, now: i64) -> Result<()> {
    let key=day_at(now)?;
    let revision: i64=db.query_row("SELECT revision FROM study_order_state WHERE singleton=1 AND day=?1 AND basis=revision AND head IS NOT NULL", [&key], |row|row.get(0))?;
    let source_generation: i64=db.query_row("SELECT change_generation FROM queue_capture_recall_window_state WHERE singleton=1", [], |row|row.get(0))?;
    let generation:i64=db.query_row("UPDATE queue_capture_recall_window_state SET next_generation=next_generation-1,stage_generation=next_generation-1 WHERE singleton=1 RETURNING stage_generation",[],|row|row.get(0))?;
    let mut remaining=super::CAPTURE_BYTES;
    let (mut captures,ordinary,capture_next_due)=capture_base_window(db,&mut remaining,now)?;
    let mut pending=VecDeque::new();
    let quantum=super::Quantum::default();
    let deadline=Instant::now()+super::READ_BUDGET;
    let scan_pending=crate::daily_plan::complete_inline(add_recall_offers(db,&key,revision,Some(source_generation),&mut pending,&mut remaining,deadline,None,&quantum))?;
    let mixed_recall = pending.front().map(|item| item.entry.clone());
    captures.extend(pending.into_iter().map(|item|item.entry));
    captures.extend(ordinary); captures.truncate(1);
    let (games,games_pending,game_next_due)=match crate::game_source_capture::capture(db,&key,now,deadline) {
        Ok(result)=>(result.candidates,false,result.next_due), Err(_)=>(Vec::new(),true,None),
    };
    stage_with_capture(db,generation,&[],&captures,scan_pending,source_generation,capture_next_due,&games,games_pending,game_next_due)?;
    let tx=db.transaction()?;
    ensure!(tx.query_row("SELECT change_generation=?1 AND stage_generation=?2 FROM queue_capture_recall_window_state WHERE singleton=1",(source_generation,generation),|row|row.get::<_,bool>(0))?,Preparing);
    let mixed_head: i64 = tx.query_row("SELECT head FROM study_order_state WHERE singleton=1", [], |row| row.get(0))?;
    tx.execute("DELETE FROM study_order_entry WHERE generation=?1 AND ordinal=?2", (mixed_head,RECALL_ORDINAL))?;
    if let Some(entry) = mixed_recall.as_ref() { insert_entry(&tx,mixed_head,RECALL_ORDINAL,entry)?; }
    tx.execute("UPDATE queue_capture_recall_window_state SET head=?1,cursor=0,size=?2,basis=?3,day=?4,scan_pending=?5,published_generation=?6,next_due=?7,stage_generation=NULL WHERE singleton=1",(generation,captures.len() as i64,revision,&key,scan_pending,source_generation,capture_next_due))?;
    tx.execute("UPDATE queue_games_window_state SET scan_pending=?1,retry_at=?2 WHERE singleton=1",(games_pending,now+15))?;
    if !games_pending { tx.execute("UPDATE queue_games_window_state SET head=?1,cursor=0,size=?2,basis=?3,day=?4,next_due=?5,source_generation=(SELECT personal_tactics FROM daily_clock WHERE singleton=1) WHERE singleton=1",(generation,games.len() as i64,revision,&key,game_next_due))?; }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
fn prepare_test_order(db: &mut Connection, now: i64) -> Result<()> {
    // Some predecessor fixtures use the current worker to create an issued
    // exercise before restoring the previous table shape for migration.
    match db.prepare("SELECT opening_prepared FROM study_order_entry LIMIT 0") {
        Ok(_) => {}
        Err(rusqlite::Error::SqlInputError { msg: message, .. }
            | rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.starts_with("no such column: opening_prepared") =>
        {
            crate::db::install_prepared_opening_content(db)?;
        }
        Err(error) => return Err(error.into()),
    }
    let key = day_at(now)?;
    let Some((generation, revision)) = reserve(db, &key, false, false)? else {
        return Ok(());
    };
    let Some(mut input) = capture(db, &key, None)? else {
        return Ok(());
    };
    assert_eq!(revision, input.revision);
    let (entries, complete, opening_unavailable) =
        crate::daily_plan::complete_inline(input.build_ready(
            db, Instant::now() + super::READ_BUDGET, None, &super::Quantum::default(),
        ));
    let parked = (!input.paused_witnesses.is_empty() || input.retry_scan_pending)
        .then(|| WitnessRecovery::capture(db, &mut input))
        .transpose()?;
    stage(db, generation, &entries)?;
    let tx = db.transaction()?;
    let applied = publish(
        &tx,
        generation,
        input.revision,
        input.selected,
        &key,
        entries.len(),
        complete,
        opening_unavailable,
    )?;
    if applied && let Some(parked) = parked {
        parked.apply(&tx, &key)?;
    }
    tx.commit()?;
    Ok(())
}

fn arm_replacement_capture(
    db: &Connection,
    key: &str,
    basis: super::DueBasis,
) -> Result<Option<i64>> {
    if !basis.current(db, key, Utc::now().timestamp())? {
        return Ok(None);
    }
    // Arm the shared invalidation revision without claiming either Order stage.
    // A dirty published head alone does not make trigger writes advance revision.
    Ok(Some(db.query_row(
        "UPDATE study_order_state SET captured_revision=revision
         WHERE singleton=1 RETURNING revision",
        [],
        |row| row.get(0),
    )?))
}

#[cfg(test)]
type HeldDueCapture = (tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>);

#[cfg(test)]
thread_local! {
    static HELD_DUE_CAPTURE: std::cell::RefCell<Option<HeldDueCapture>> = const { std::cell::RefCell::new(None) };
    static DUE_COMMIT_STARTED: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// A replacement Due lane captures its Order window without taking the ordinary
/// builder's stage. Only the short final writer claim publishes either head.
pub(super) async fn replace_due(
    path: &std::path::Path,
    preparation: Preparation<'_>,
    key: String,
    due_generation: i64,
    coverage: i64,
    deadline: Instant,
    quantum: &super::Quantum,
) -> Result<bool> {
    let capture_deadline = deadline.min(Instant::now() + super::READ_BUDGET);
    ensure!(Instant::now() < capture_deadline, Preparing);
    let basis = super::DueBasis { coverage, generation: due_generation };
    let arm_key = key.clone();
    let Some(armed_revision) = preparation.write_resumable(capture_deadline, move |db| {
        arm_replacement_capture(db, &arm_key, basis)
    }).await? else {
        return Ok(false);
    };
    let db = super::capture_before(path, capture_deadline, preparation.shutdown())?;
    quantum.limit_sql(&db, capture_deadline, preparation.shutdown());
    let snapshot = db.unchecked_transaction()?;
    let Some(mut input) = capture_resumable(
        &snapshot, &key, Some(LaneReplacement::Due(due_generation)), capture_deadline, preparation.shutdown(), quantum,
    ).await? else {
        return Ok(false);
    };
    if input.revision != armed_revision {
        return Ok(false);
    }
    let captured_size = staged_due_size(&snapshot, &key, due_generation)?;
    let (entries, complete, opening_unavailable) =
        input.build_ready(&snapshot, capture_deadline, preparation.shutdown(), quantum).await;
    let witnesses = WitnessRecovery::capture(&snapshot, &mut input)?;
    snapshot.commit()?;
    ensure!(Instant::now() < capture_deadline, Preparing);
    let reserve_key = key.clone();
    let Some((generation, stage_revision)) = preparation.write_resumable(deadline, move |db| {
        reserve(db, &reserve_key, true, false)
    }).await? else { return Ok(false) };
    if stage_revision != armed_revision { return Ok(false); }
    let staged_entries = entries.clone();
    preparation.write_resumable(deadline, move |db| {
        stage(db, generation, &staged_entries)
    }).await?;
    #[cfg(test)]
    if let Some((captured, resume)) = HELD_DUE_CAPTURE.with(|hook| hook.take()) {
        let _ = captured.send(());
        let _ = resume.await;
    }
    let publication = DuePublication {
        generation,
        basis,
        key,
        revision: armed_revision,
        selected: input.selected,
        captured_size,
        entries,
        complete,
        opening_unavailable,
        witnesses,
    };
    preparation.write_resumable(deadline, move |db| publication.publish(db)).await
}

struct DuePublication {
    generation: i64,
    basis: super::DueBasis,
    key: String,
    revision: i64,
    selected: i64,
    captured_size: i64,
    entries: Vec<Entry>,
    complete: bool,
    opening_unavailable: bool,
    witnesses: WitnessRecovery,
}

impl DuePublication {
    fn publish(&self, db: &mut Connection) -> Result<bool> {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !self.basis.current(&tx, &self.key, Utc::now().timestamp())?
            || staged_due_size(&tx, &self.key, self.basis.generation)? != self.captured_size
            || !tx.query_row(
                "SELECT revision=?1 AND (SELECT selected FROM queue_state WHERE singleton=1)=?2
                 FROM study_order_state WHERE singleton=1",
                (self.revision, self.selected),
                |row| row.get(0),
            )?
        {
            return Ok(false);
        }
        let before = tx.total_changes();
        let generation = self.generation;
        super::activate_due(&tx, &self.key, self.basis.generation, self.basis.coverage)?;
        let revision = tx.query_row(
            "SELECT revision FROM study_order_state WHERE singleton=1", [], |row| row.get(0),
        )?;
        ensure!(publish(
            &tx, generation, revision, self.selected, &self.key, self.entries.len(),
            self.complete, self.opening_unavailable,
        )?, Preparing);
        self.witnesses.apply(&tx, &self.key)?;
        ensure!(tx.total_changes() - before <= DUE_PUBLICATION_WRITE_LIMIT, "Due publication exceeded its write budget");
        #[cfg(test)]
        DUE_COMMIT_STARTED.set(Some(Instant::now()));
        tx.commit()?;
        Ok(true)
    }
}

#[derive(Clone, Copy)]
enum LaneReplacement {
    Opening(i64),
    Due(i64),
}

pub(super) struct StagedOrder {
    revision: i64,
    selected: i64,
    generation: i64,
    size: usize,
    complete: bool,
    opening_unavailable: bool,
    witnesses: WitnessRecovery,
    manual: bool,
}

impl StagedOrder {
    pub(super) fn stage(
        path: &std::path::Path,
        preparation: Preparation<'_>,
        key: &str,
        opening_head: i64,
        deadline: Instant,
    ) -> Result<Option<Self>> {
        crate::daily_plan::complete_inline(Self::stage_replacement(path, preparation, key, Some(opening_head), deadline, &super::Quantum::default(), false))
    }

    pub(super) async fn stage_replacement(
        path: &std::path::Path,
        preparation: Preparation<'_>,
        key: &str,
        opening_head: Option<i64>,
        deadline: Instant,
        quantum: &super::Quantum,
        manual: bool,
    ) -> Result<Option<Self>> {
        let capture_deadline = deadline.min(Instant::now() + super::READ_BUDGET);
        ensure!(Instant::now() < capture_deadline, Preparing);
        let stage_kind = if manual { Stage::Rebuild } else if matches!(preparation, Preparation::Forecast(..)) { Stage::Forecast } else { Stage::Required };
        let reserve_key = key.to_owned();
        let Some((generation, revision)) = super::stage_write(preparation, manual, capture_deadline, move |db| {
            reserve_stage(db, &reserve_key, true, stage_kind)
        }).await? else { return Ok(None) };
        let db = super::capture_before(path, capture_deadline, preparation.shutdown())?;
        let tx = db.unchecked_transaction()?;
        let input = capture_resumable(
            &tx, key, opening_head.map(LaneReplacement::Opening),
            capture_deadline, preparation.shutdown(), quantum,
        ).await?;
        let Some(mut input) = input.filter(|input| input.revision == revision) else {
            return Ok(None);
        };
        let (entries, complete, opening_unavailable) =
            input.build_ready(&tx, capture_deadline, preparation.shutdown(), quantum).await;
        let witnesses = WitnessRecovery::capture(&tx, &mut input)?;
        tx.commit()?;
        ensure!(Instant::now() < capture_deadline, Preparing);
        let size = entries.len();
        let selected = input.selected;
        super::stage_write(preparation, manual, deadline, move |db| stage(db, generation, &entries)).await?;
        Ok(Some(Self { revision, selected, generation, size, complete, opening_unavailable, witnesses, manual }))
    }

    pub(super) fn current(&self, db: &Connection, key: &str) -> Result<bool> {
        let claim = if self.manual { "rebuild_stage IS ?1" } else { "(required_stage IS ?1 OR forecast_stage IS ?1)" };
        Ok(db.query_row(
            &format!("SELECT {claim} AND revision=?2 AND
                (SELECT selected FROM queue_state WHERE singleton=1)=?3 AND
                (SELECT current_day FROM daily_clock)=?4
             FROM study_order_state WHERE singleton=1"),
            (self.generation, self.revision, self.selected, key),
            |r| r.get(0),
        )?)
    }

    pub(super) fn activate(&self, db: &Connection, key: &str) -> Result<()> {
        let revision = db.query_row(
            "SELECT revision FROM study_order_state WHERE singleton=1",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            publish_with_stage(
                db,
                self.generation,
                revision,
                self.selected,
                key,
                self.size,
                self.complete,
                self.opening_unavailable,
                self.manual,
            )?,
            Preparing
        );
        self.witnesses.apply(db, key)
    }
}

fn staged_due_size(db: &Connection, key: &str, generation: i64) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce((SELECT remaining FROM daily_due_size WHERE day=?1 AND generation=?2),0)",
        (key, generation),
        |row| row.get(0),
    )?)
}

#[cfg(test)]
pub(super) fn peek_test(db: &Connection, now: i64) -> Result<Option<(String, String)>> {
    let key = day_at(now)?;
    let Some(mut input) = capture(db, &key, None)? else {
        return Err(Preparing.into());
    };
    let selected = input.selected;
    let Some(entry) = input.choose(selected) else {
        ensure!(input.lanes_ready, Preparing);
        return Ok(None);
    };
    Ok(Some((entry.card, entry.kind)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;

    fn prepare_two_due_opening_moves(db: &mut Connection, now: i64) -> Result<()> {
        crate::catalog::save_opening(
            db,
            &crate::catalog::OpeningInput {
                name: "Two due moves".into(),
                color: "white".into(),
                route: crate::chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main,
                start_at: 0,
            },
            None,
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?1+(answers<>json_array('e2e4'))
             FROM active_cards WHERE kind='opening'",
            [now - 172_800],
        )?;
        while !queue_store::seed_batch(db)? {}
        super::super::prepare_test_day(db, now)
    }

    #[test]
    fn missed_opening_waits_for_its_saved_distinct_accepted_cards_and_resumes_in_order() -> Result<()> {
        for required in [3, 15] {
            check_opening_retry_spacing(required)?;
        }
        Ok(())
    }

    fn check_opening_retry_spacing(required: i64) -> Result<()> {
        use crate::{review, study};
        use serde_json::{Value, json};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("deferred-opening.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp() - 86_400;
        let command_time = std::cell::Cell::new(now);
        crate::catalog::save_opening(
            &db,
            &crate::catalog::OpeningInput {
                name: "Interrupted Italian".into(),
                color: "white".into(),
                route: crate::chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. O-O *")?.main,
                start_at: 0,
            },
            None,
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,?1+CASE json_extract(answers,'$[0]')
                WHEN 'e2e4' THEN 0 WHEN 'g1f3' THEN 1 WHEN 'f1c4' THEN 2 ELSE 2592000 END
             FROM active_cards WHERE kind='opening'",
            [now - 172_800],
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        let dataset = crate::db::dataset(&db)?;
        let first = review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
            .context("opening group")?;
        let mut view = serde_json::to_value(first)?;
        let command = |db: &mut Connection, view: &Value, action: Value| -> Result<Value> {
            review::opening_command_at(db, serde_json::from_value(json!({
                "dataset": dataset, "run": view["opening"]["run"],
                "revision": view["opening"]["revision"], "action": action,
            }))?, command_time.get())
        };
        view = command(&mut db, &view, json!({"kind":"play","movement":"e2e4"}))?["view"].clone();
        view = command(&mut db, &view, json!({"kind":"advance"}))?["view"].clone();
        // Rehearse a schema-99 cutover with a deep active prompt and accepted
        // earlier commands. The one sidecar write can recover its authored ply.
        db.execute(
            "UPDATE opening_session_run SET exercise=json_remove(exercise,'$.first_ply','$.source_epoch') WHERE id=?1",
            [view["opening"]["run"].as_i64().context("run id")?],
        )?;
        Database::remove_opening_retry_fixture(&db)?;
        Database::remove_daily_queue_preferences_fixture(&db)?;
        db.pragma_update(None, "user_version", 99)?;
        let receipts: i64 = db.query_row("SELECT count(*) FROM opening_session_receipt", [], |r| r.get(0))?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::open(&path)?;
        assert_eq!(db.query_row("SELECT count(*) FROM retained_opening_first_ply", [], |r| r.get::<_, i64>(0))?,1);
        assert_eq!(db.query_row("SELECT count(*) FROM opening_session_receipt", [], |r| r.get::<_, i64>(0))?,receipts);
        let miss_command = json!({"kind":"play","movement":"f1c4"});
        let missed = command(&mut db, &view, miss_command.clone())?;
        assert_eq!(missed["view"]["opening"]["feedback"]["rating"], "Again");
        let drawn: i64 = db.query_row(
            "SELECT required_completions FROM opening_route_miss", [], |r| r.get(0),
        )?;
        assert!((3..=15).contains(&drawn));
        let writes = db.total_changes();
        assert_eq!(command(&mut db, &view, miss_command)?, missed);
        assert_eq!(db.total_changes(), writes);
        // Pin a boundary value after proving that normal acceptance drew and
        // saved a value and that receipt delivery performed no new writes.
        db.execute("UPDATE opening_route_miss SET required_completions=?1", [required])?;
        let correction = command(&mut db, &missed["view"], json!({"kind":"play","movement":"g1f3"}))?;
        assert_eq!(correction["view"]["opening"]["phase"], "complete");
        command(&mut db, &correction["view"], json!({"kind":"leave"}))?;
        db.execute(
            "UPDATE learning SET due_at=?1 WHERE card_id IN
             (SELECT id FROM active_cards WHERE kind='opening' AND answers=json_array('e2e4'))",
            [now - 60],
        )?;
        db.execute(
            "UPDATE daily_day SET high_water=(SELECT sequence FROM daily_clock WHERE singleton=1)
             WHERE day=?1", [day_at(now)?],
        )?;
        super::super::prepare_test_day(&mut db, now)?;
        super::super::prepare_test_day(&mut db, now)?;
        assert!(review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?.is_none(),
            "the whole exact route waits even if earlier and later targets are due");

        let fen = crate::chess::fen(&crate::chess::position("")?);
        for index in 0..required {
            let card = format!("other-{index:02}");
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES(?1,'tactic',?1,'white',?2,?1,json_array('e2e4'))",
                (&card, &fen),
            )?;
            db.execute(
                "INSERT INTO learning VALUES(?1,5,3,?2,?2)", (card, now-86_400),
            )?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        drop(db);
        let mut db = Database::open(&path)?;
        let now = Utc::now().timestamp();
        command_time.set(now);
        assert_eq!(db.query_row(
            "SELECT required_completions FROM opening_route_miss", [], |r| r.get::<_, i64>(0),
        )?, required);
        let mut after = None;
        for completed in 0..required {
            super::super::prepare_test_day(&mut db, now)?;
            let next = review::next_at(&mut db, study::Next { after, dataset: Some(dataset.clone()) }, now)?
                .context("ordinary intervening card")?;
            assert_eq!(next.kind, "tactic");
            let answer = || study::AnswerIntentV1 {
                attempt: next.attempt, dataset: dataset.clone(),
                action: study::AnswerAction::Play("e2e4".to_owned()),
            };
            review::answer(&mut db, answer())?;
            review::answer(&mut db, answer())?;
            assert_eq!(db.query_row("SELECT value FROM study_completion_clock", [], |r| r.get::<_, i64>(0))?,
                completed + 1, "accepted retries do not duplicate completion evidence");
            after = Some(next.attempt);
        }
        {
            let day = day(&db, &day_at(now)?)?.context("current day")?;
            let revision = db.query_row("SELECT revision FROM study_order_state", [], |r| r.get(0))?;
            let mut pending = VecDeque::new();
            let mut remaining = super::super::CAPTURE_BYTES;
            let quantum = super::super::Quantum::default();
            assert!(daily_plan::complete_inline(add_opening_retry_offers(
                &db, &day, revision, None, &mut pending, &mut remaining,
                Instant::now(), None, &quantum,
            ))?, "a scan expiring before its first page still needs background work");
            assert!(pending.is_empty());
            assert!(!daily_plan::complete_inline(add_opening_retry_offers(
                &db, &day, revision, None, &mut pending, &mut remaining,
                Instant::now() + Duration::from_secs(2), None, &quantum,
            ))?);
            assert_eq!(pending.len(), 1, "the same cursor recovers its ready opening");
        }
        db.execute(
            "UPDATE cards SET answers=json_array('not-a-legal-chess-move')
             WHERE kind='opening' AND answers=json_array('e1g1')",
            [],
        )?;
        super::super::prepare_test_day(&mut db, now)?;
        {
            use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
            let tx = db.transaction()?;
            let selected = queue_store::select(&tx, now)?.context("addressed route retry")?;
            let pass = selected.opening_pass.context("prepared exact continuation")?;
            tx.flush_prepared_statement_cache();
            tx.authorizer(Some(|event: AuthContext<'_>| match event.action {
                AuthAction::Read { table_name: "opening_route_miss", column_name: "after_completion" | "required_completions" }
                | AuthAction::Read { table_name: "study_completion_clock" | "study_recent_completion"
                    | "queue_issued" | "queue_opening_pass" | "study_order_entry", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            }));
            let issued = crate::opening_line::start_pass(
                &tx, &selected.card, selected.work, now, Some(crate::opening_line::PassContent {
                    line: pass.line, version: pass.version, targets: pass.targets, prepared: pass.prepared,
                }),
            );
            tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
            tx.rollback()?;
            assert_eq!(serde_json::to_value(issued?)?["opening"]["role"], "replay");
        }
        let resumed = review::next_at(&mut db, study::Next { after, dataset: Some(dataset.clone()) }, now)?
            .context("ready interrupted route")?;
        let mut view = serde_json::to_value(resumed)?;
        assert_eq!(view["opening"]["role"], "replay");
        assert_eq!(view["opening"]["prompts"], 3, "{view}");
        view = command(&mut db, &view, json!({"kind":"replay"}))?["view"].clone();
        view = command(&mut db, &view, json!({"kind":"advance"}))?["view"].clone();
        assert_eq!(view["opening"]["role"], "scheduled");
        assert_eq!(view["opening"]["index"], 1);
        view = command(&mut db, &view, json!({"kind":"play","movement":"g1f3"}))?["view"].clone();
        assert_eq!(view["opening"]["feedback"]["rating"], "Good");
        view = command(&mut db, &view, json!({"kind":"advance"}))?["view"].clone();
        assert_eq!(view["opening"]["role"], "scheduled");
        assert_eq!(view["opening"]["index"], 2, "{view}");
        view = command(&mut db, &view, json!({"kind":"play","movement":"f1c4"}))?["view"].clone();
        assert_eq!(view["opening"]["phase"], "complete");
        assert_eq!(view["opening"]["feedback"]["rating"], "Good");
        assert_eq!(db.query_row("SELECT count(*) FROM opening_route_miss", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn predecessor_accepted_miss_handoff_preserves_its_saved_repeat() -> Result<()> {
        use crate::{review, study};
        use serde_json::{Value, json};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("accepted-predecessor-opening.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        prepare_two_due_opening_moves(&mut db, now)?;
        let view = serde_json::to_value(review::next_at(
            &mut db, study::Next { after: None, dataset: None }, now,
        )?.context("opening session")?)?;
        let input = |view: &Value, action: Value| json!({
            "dataset": view["dataset"], "run": view["opening"]["run"],
            "revision": view["opening"]["revision"], "action": action,
        });
        let miss = input(&view, json!({"kind":"play","movement":"d2d4"}));
        let accepted = review::opening_command_at(&mut db, serde_json::from_value(miss.clone())?, now)?;
        assert_eq!(accepted["view"]["opening"]["feedback"]["rating"], "Again");
        let assessment = accepted["view"]["opening"]["assessment"].as_i64().context("saved Again")?;
        let card: String = db.query_row("SELECT card_id FROM attempts WHERE id=?1", [assessment], |r| r.get(0))?;
        assert!(matches!(queue_store::admit_repeat(&db, &card, assessment, now)?, queue_store::RepeatOutcome::Deferred { .. }));
        // Reconstruct the schema-99 storage boundary with its original spaced
        // Queue effect. The accepted command bytes above already have the
        // predecessor Correction shape.
        db.execute(
            "UPDATE opening_session_run SET exercise=json_remove(exercise,'$.first_ply','$.source_epoch') WHERE id=?1",
            [view["opening"]["run"].as_i64().context("run id")?],
        )?;
        Database::remove_opening_retry_fixture(&db)?;
        Database::remove_daily_queue_preferences_fixture(&db)?;
        db.pragma_update(None, "user_version", 99)?;
        let repeat = |db: &Connection| -> Result<(i64,i64,i64)> {
            Ok(db.query_row(
                "SELECT available_after,accepted_at,obligation FROM queue_pending WHERE card_id=?1",
                [&card], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
            )?)
        };
        let old_repeat = repeat(&db)?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::open(&path)?;
        let writes = db.total_changes();
        assert_eq!(review::opening_command_at(&mut db, serde_json::from_value(miss)?, now)?, accepted);
        assert_eq!(db.total_changes(), writes);
        let correction = input(&accepted["view"], json!({"kind":"play","movement":"e2e4"}));
        let handoff = review::opening_command_at(&mut db, serde_json::from_value(correction.clone())?, now)?;
        assert_eq!(handoff["view"]["opening"]["phase"], "complete");
        assert_eq!(handoff["view"]["opening"]["index"], 0);
        assert_eq!(handoff["view"]["opening"]["assessment"], assessment);
        let writes = db.total_changes();
        assert_eq!(review::opening_command_at(&mut db, serde_json::from_value(correction)?, now)?, handoff);
        assert_eq!(db.total_changes(), writes);
        review::opening_command_at(&mut db, serde_json::from_value(input(&handoff["view"], json!({"kind":"leave"})))?, now)?;
        assert_eq!(repeat(&db)?, old_repeat);
        assert_eq!(db.query_row("SELECT count(*) FROM attempts WHERE result IS NOT NULL", [], |r| r.get::<_,i64>(0))?, 1);
        assert_eq!(db.query_row("SELECT count(*) FROM opening_route_miss", [], |r| r.get::<_,i64>(0))?, 0);
        Ok(())
    }

    #[test]
    fn withdrawn_predecessor_prompt_cannot_resume_on_a_restored_route() -> Result<()> {
        use serde_json::json;

        let files = tempfile::tempdir()?;
        let path = files.path().join("withdrawn-active-predecessor.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        prepare_two_due_opening_moves(&mut db, now)?;
        let view = serde_json::to_value(crate::review::next_at(&mut db,
            crate::study::Next { after: None, dataset: None }, now)?.context("issued predecessor")?)?;
        let line: String = db.query_row("SELECT id FROM active_opening_routes", [], |r| r.get(0))?;
        crate::opening_catalog::archive_line(&db,&line)?;
        db.execute(
            "UPDATE opening_session_run SET exercise=json_remove(exercise,'$.first_ply','$.source_epoch')
             WHERE id=(SELECT run FROM opening_session_current)",
            [],
        )?;
        Database::remove_opening_retry_fixture(&db)?;
        Database::remove_daily_queue_preferences_fixture(&db)?;
        db.pragma_update(None, "user_version", 99)?;
        drop(db);
        Database::migrate_games(&path)?;
        let mut db = Database::open(&path)?;
        assert_eq!(db.query_row("SELECT count(*) FROM retained_opening_first_ply", [], |r| r.get::<_,i64>(0))?,0);
        let restored = crate::catalog::save_opening(
            &db, &crate::catalog::OpeningInput {
                name: "Two due moves".into(), color: "white".into(),
                route: crate::chess::parse_gap_pgn("1. e4 e5 2. Nf3 *")?.main, start_at: 0,
            }, Some(&line),
        )?;
        assert_eq!(restored, line);
        let shown = crate::opening_line::current_at(&db, now)?.context("retained stale phase")?;
        assert_eq!(serde_json::to_value(shown)?["opening"]["phase"], "changed");
        let reply = crate::review::opening_command_at(
            &mut db,
            serde_json::from_value(json!({
                "dataset":view["dataset"], "run":view["opening"]["run"],
                "revision":view["opening"]["revision"], "action":{"kind":"play","movement":"d2d4"},
            }))?, now,
        )?;
        assert_eq!(reply["view"]["opening"]["phase"], "changed");
        assert_eq!(db.query_row("SELECT count(*) FROM attempts WHERE result IS NOT NULL", [], |r| r.get::<_,i64>(0))?,0);
        Ok(())
    }

    #[test]
    fn retry_scan_does_not_restart_at_rejected_exact_witnesses() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = Database::init(&files.path().join("checkpoint-pages.sqlite3"))?;
        let now = Utc::now().timestamp();
        prepare_two_due_opening_moves(&mut db, now)?;
        let (line, raw): (String, String) = db.query_row(
            "SELECT id,route FROM active_opening_routes", [], |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        let (card, version, epoch): (String, String, i64) = db.query_row(
            "SELECT c.id,c.answer_version,r.epoch FROM cards c
             JOIN current_opening_catalog_reply r ON r.card=c.id WHERE c.answers=json_array('e2e4')",
            [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        )?;
        for index in 0..WINDOW {
            let obsolete = format!("obsolete-retry-{index}");
            db.execute(
                "INSERT INTO openings(id,repertoire_id,name,color,route,canonical_route,start_at,archived)
                 SELECT ?1,repertoire_id,name,color,route,canonical_route,start_at,0 FROM openings WHERE id=?2",
                (&obsolete,&line),
            )?;
            db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
            db.execute(
                "INSERT INTO opening_route_miss(line,version,route_epoch,ply,card,answer_version,reply_epoch,assessment,after_completion)
                 SELECT ?1,'superseded',epoch,0,?2,?3,?4,?5,0 FROM active_opening_route_identity WHERE id=?1",
                (&obsolete,&card,&version,epoch,db.last_insert_rowid()),
            )?;
        }
        db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
        let accepted = db.last_insert_rowid();
        crate::opening_retry::record(
            &db, &crate::opening_retry::Address { route_epoch: crate::opening_catalog::line_epoch(&db,&line)?.unwrap(), line, version: crate::chess::id(&[&raw]), ply: 0 },
            &card, &version, epoch, accepted, None, 0,
        )?;
        let required: i64 = db.query_row(
            "SELECT required_completions FROM opening_route_miss WHERE assessment=?1", [accepted], |r| r.get(0),
        )?;
        for index in 0..required {
            crate::opening_retry::completed(&db, &format!("completed-{index}"))?;
        }
        let key = day_at(now)?;
        let quantum = super::super::Quantum::default();
        let mut found = false;
        for page in 0..8 {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut input = daily_plan::complete_inline(capture_resumable(
                &db, &key, None, deadline, None, &quantum,
            ))?.context("prepared snapshot")?;
            let (order, complete, _) = daily_plan::complete_inline(input.build_ready(
                &db, deadline, None, &quantum,
            ));
            found = order.iter().any(|entry| entry.opening_retry == Some(accepted));
            if page == 0 {
                assert!(!found, "one turn cannot inspect an unbounded number of retries");
                assert!(!complete && input.retry_scan_pending,
                    "a rejected candidate window cannot certify an empty queue");
            }
            if found {
                break;
            }
        }
        assert!(found, "the first valid retry follows an entire page of rejected exact witnesses");
        Ok(())
    }

    #[test]
    fn paused_openings_do_not_hide_an_independent_due_opening_past_the_window() -> Result<()> {
        use crate::{catalog, chess, opening_retry, review, study};
        use pgn_reader::shakmaty::Position;

        let files = tempfile::tempdir()?;
        let mut db = Database::init(&files.path().join("ordinary-window-behind-pauses.sqlite3"))?;
        let now = Utc::now().timestamp();
        let root = chess::position("")?;
        let position = chess::fen(&root);
        let mut paused = 0;
        let mut repertoire = None;
        'prelude: for first in chess::legal(&root) {
            let mut after_first = root.clone();
            after_first.play_unchecked(chess::parse_move(&root,&first)?);
            for second in chess::legal(&after_first) {
                let mut at_reply = after_first.clone();
                at_reply.play_unchecked(chess::parse_move(&after_first,&second)?);
                let last = chess::legal(&at_reply).into_iter().next().context("learner answer")?;
                let route = chess::Route { fen: position.clone(), moves: vec![first.clone(), second, last] };
                let line = catalog::save_opening(
                    &db, &catalog::OpeningInput {
                        name: "Paused authored routes".into(), color: "white".into(), route, start_at: 2,
                    },
                    repertoire.as_deref(),
                )?;
                repertoire.get_or_insert_with(|| line.clone());
                let (card, version, epoch): (String,String,i64) = db.query_row(
                    "SELECT c.id,c.answer_version,r.epoch FROM cards c
                     JOIN current_opening_catalog_reply r ON r.card=c.id WHERE c.position_id=?1",
                    [chess::position_id(&at_reply)], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
                )?;
                db.execute("INSERT INTO learning VALUES(?1,5,3,?2,?2)", (&card, now-86_400))?;
                db.execute("INSERT INTO attempts(card_id) VALUES(?1)", [&card])?;
                let assessment = db.last_insert_rowid();
                let raw: String = db.query_row("SELECT route FROM active_opening_routes WHERE id=?1",
                    [&line], |r| r.get(0))?;
                let route_epoch = crate::opening_catalog::line_epoch(&db, &line)?.context("route incarnation")?;
                opening_retry::record(
                    &db, &opening_retry::Address { line, version: chess::id(&[&raw]), route_epoch, ply: 2 },
                    &card, &version, epoch, assessment, None, 0,
                )?;
                paused += 1;
                if paused > WINDOW {
                    break 'prelude;
                }
            }
        }
        let independent = catalog::save_opening(
            &db, &catalog::OpeningInput {
                name: "Independent opening after the window".into(), color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main, start_at: 0,
            }, None,
        )?;
        let independent_card: String = db.query_row("SELECT id FROM active_cards WHERE repertoire_id=?1",
            [&independent], |r| r.get(0))?;
        db.execute("INSERT INTO learning VALUES(?1,5,3,?2,?2)", (&independent_card, now-60))?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        // Keep the prepared Daily lanes but start a cold Order witness scan.
        db.execute("DELETE FROM study_order_retry_defer", [])?;

        let key = day_at(now)?;
        let quantum = super::super::Quantum::default();
        let mut offered = false;
        for round in 0..8 {
            let (generation, revision) = reserve(&db, &key, true, false)?.context("order writer stage")?;
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut input = daily_plan::complete_inline(capture_resumable(
                &db, &key, None, deadline, None, &quantum,
            ))?.context("same-day order snapshot")?;
            let (entries, complete, unavailable) = daily_plan::complete_inline(input.build_ready(
                &db, deadline, None, &quantum,
            ));
            if round == 0 {
                assert!(entries.is_empty() && !complete,
                    "a full window of paused addresses cannot certify exhaustion");
            }
            let recovery = WitnessRecovery::capture(&db, &mut input)?;
            stage(&mut db, generation, &entries)?;
            let tx = db.transaction()?;
            assert!(publish(&tx, generation, revision, input.selected, &key, entries.len(), complete, unavailable)?);
            recovery.apply(&tx,&key)?;
            tx.commit()?;
            if entries.iter().any(|entry| entry.card == independent_card) {
                offered = true;
                break;
            }
        }
        assert!(offered, "bounded deferrals reach the independent opening behind the paused window");
        review::next_at(&mut db, study::Next { after: None, dataset: None }, now)?
            .context("real Next consumes the later independent opening")?;
        assert_eq!(db.query_row("SELECT card_id FROM queue_issued", [], |r| r.get::<_,String>(0))?,
            independent_card);
        Ok(())
    }

    #[test]
    fn expired_group_encoding_leaves_the_ordinary_inventory() -> Result<()> {
        use std::cell::Cell;

        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("group-expiry.sqlite3"))?;
        let now = Utc::now().timestamp();
        prepare_two_due_opening_moves(&mut db, now)?;
        let mut input = capture(&db, &day_at(now)?, None)?.context("daily inventory")?;
        let before = (input.balance, input.reviews, input.introductions);
        let selected = input.selected;
        let first = input.choose(selected).context("ordinary anchor")?;
        let quantum = super::super::Quantum::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut witnesses = HashMap::new();
        for entry in std::iter::once(&first).chain(&input.review[0]) {
            let witness = daily_plan::complete_inline(opening_pass::prepare_one(
                &db, &input.day, None, entry, &mut input.remaining, deadline, &quantum,
            ))?.context("independently prepared opening")?;
            witnesses.insert(entry.card.clone(), witness);
        }
        let ready = witnesses.keys().map(String::as_str).collect();
        let group = daily_plan::complete_inline(opening_pass::connect(
            &first.card, &ready, &witnesses, &[], 4, deadline, &quantum,
        ))?.context("feasible opening group")?;
        assert_eq!(group.pass.members.len(), 2);
        let second = input.review[0].front().context("pending companion")?.card.clone();
        let inventory = (input.balance, input.reviews, input.introductions, input.remaining);
        let checks = Cell::new(0);
        let result = daily_plan::complete_inline(input.take_group(
            group, &first, &witnesses, before, selected, async || {
                checks.set(checks.get() + 1);
                // Expire at the final checkpoint, after encoding both
                // members and the group payload, before taking the rows.
                (checks.get() < 10).then_some(())
            },
        ));
        assert!(result.is_none());
        assert_eq!(checks.get(), 10, "expired after staging the complete group");
        assert_eq!((input.balance, input.reviews, input.introductions, input.remaining), inventory);
        assert_eq!(input.choose(selected + 1).context("ready companion")?.card, second);
        Ok(())
    }

    #[test]
    fn pgn_capture_keeps_the_active_exercise_and_replans_the_unissued_opening_prefix() -> Result<()> {
        use crate::{review, study};
        use serde_json::{Value, json};

        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("capture-pass-refill.sqlite3"))?;
        let now = Utc::now().timestamp();
        prepare_two_due_opening_moves(&mut db, now)?;
        let active = crate::review::next_at(&mut db, crate::study::Next { after: None, dataset: None }, now)?
            .context("issued opening pass")?;
        let day = day(&db, &day_at(now)?)?.context("current day")?;
        let prefix = |db: &Connection| -> Result<Vec<String>> {
            let mut remaining = super::super::CAPTURE_BYTES;
            Ok(compatible_opening_prefix(db, &day, None, &mut remaining, &|| false)?
                .into_iter().map(|(entry, _)| entry.card).collect())
        };
        let before = prefix(&db)?;
        assert_eq!(before.len(), 1, "the active pass has one prepared continuation");
        let capture = crate::tactic_capture::Command::<crate::tactic_import::Input> {
            dataset: crate::db::dataset(&db)?,
            request: "00000000-0000-4000-8000-000000000001".to_owned(),
            input: serde_json::from_value(serde_json::json!({"pgn":"1. h4 d5 2. h5 *"}))?,
        };
        let key = capture.key("capture-pgn-v1")?;
        let prepared = crate::tactic_import::fixture(capture.input)?;
        key.apply_with(&mut db, &prepared, |tx, card| {
            crate::queue_store::prepend_capture(tx, card, now)
        })?;
        assert!(prefix(&db)?.is_empty(), "the unissued opening continuation can be replanned");
        let resumed = crate::review::next_at(&mut db, crate::study::Next { after: None, dataset: None }, now)?
            .context("resumed opening exercise")?;
        assert_eq!(resumed.attempt, active.attempt);

        let dataset = crate::db::dataset(&db)?;
        let command = |db: &mut Connection, view: &Value, action: Value| {
            review::opening_command_at(db, serde_json::from_value(json!({
                "dataset": dataset,
                "run": view["opening"]["run"],
                "revision": view["opening"]["revision"],
                "action": action,
            }))?, now)
        };
        let issued = serde_json::to_value(resumed)?;
        let action = json!({"kind":"play","movement":"e2e4"});
        let played = command(&mut db, &issued, action.clone())?;
        assert_eq!(played["view"]["opening"]["feedback"]["rating"], "Good");
        let changed = command(&mut db, &played["view"], json!({"kind":"advance"}))?;
        assert_eq!(changed["view"]["opening"]["phase"], "changed");
        let leave = json!({"kind":"leave"});
        let closed = command(&mut db, &changed["view"], leave.clone())?;
        assert!(closed["view"].is_null());
        let writes = db.total_changes();
        assert_eq!(command(&mut db, &issued, action)?, played);
        assert_eq!(command(&mut db, &changed["view"], leave)?, closed);
        assert_eq!(db.total_changes(), writes, "replaying Play and Leave has no new effects");

        let select = |db: &mut Connection| {
            review::next_at(db, study::Next { after: None, dataset: Some(dataset.clone()) }, now)
        };
        assert!(matches!(select(&mut db), Err(error) if error.is::<Preparing>()));
        super::super::prepare_test_day(&mut db, now)?;
        let next = select(&mut db)?
            .context("the captured puzzle is offered after the opening leaves")?;
        let (captured, opening_attempts): (bool, i64) = db.query_row(
            "SELECT (SELECT p.tactic_source='captured' FROM attempts a
                     JOIN prepared_queue p ON p.card_id=a.card_id WHERE a.id=?1),
                    (SELECT count(*) FROM attempts a JOIN cards c ON c.id=a.card_id
                     WHERE c.kind='opening')",
            [next.attempt], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert!(captured);
        assert_eq!(opening_attempts, 1, "the unissued continuation did not start an attempt");
        Ok(())
    }

    #[test]
    fn expired_refill_copy_discards_the_optional_prefix() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("refill-expiry.sqlite3"))?;
        let now = Utc::now().timestamp();
        prepare_two_due_opening_moves(&mut db, now)?;
        crate::review::next_at(&mut db, crate::study::Next { after: None, dataset: None }, now)?
            .context("issued opening pass")?;
        let day = day(&db, &day_at(now)?)?.context("current day")?;
        let mut remaining = super::super::CAPTURE_BYTES;
        assert_eq!(
            compatible_opening_prefix(&db, &day, None, &mut remaining, &|| false)?.len(),
            1,
        );

        let copying = Arc::new(AtomicBool::new(false));
        let observed = copying.clone();
        db.flush_prepared_statement_cache();
        db.authorizer(Some(move |event: AuthContext<'_>| {
            if matches!(event.action, AuthAction::Read {
                table_name: "study_order_entry", column_name: "opening_prepared",
            }) {
                observed.store(true, Ordering::Relaxed);
            }
            Authorization::Allow
        }));
        let mut remaining = super::super::CAPTURE_BYTES;
        let prefix = compatible_opening_prefix(&db, &day, None, &mut remaining, &|| {
            copying.load(Ordering::Relaxed)
        });
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert!(copying.load(Ordering::Relaxed), "reached the prepared member read");
        assert!(matches!(prefix, Err(error) if error.is::<Preparing>()));
        Ok(())
    }

    #[test]
    fn addressed_witness_search_reaches_a_valid_route_after_the_first_page() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut db = Database::init(&root.path().join("witness-page.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let root_route = crate::chess::parse_gap_pgn("1. e4 *")?.main;
        let book = crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
            name: "Page test".into(),
            color: "white".into(),
            route: root_route.clone(),
            start_at: 0,
        }, None)?;
        for black in ["a7a6", "a7a5", "b7b6", "b7b5", "c7c6", "c7c5", "d7d6", "d7d5",
            "e7e6", "e7e5", "f7f6", "f7f5", "g7g6", "g7g5", "h7h6", "h7h5"]
        {
            let left_knight = if black == "a7a6" { "b8c6" } else { "b8a6" };
            let right_knight = if black == "f7f6" { "b8c6" } else { "g8f6" };
            for knight in [left_knight, right_knight] {
                crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
                    name: "Addressed alternative".into(),
                    color: "white".into(),
                    route: crate::chess::Route {
                        fen: root_route.fen.clone(),
                        moves: vec!["e2e4".into(), black.into(), "g1f3".into(), knight.into()],
                    },
                    start_at: 0,
                }, Some(&book))?;
            }
        }
        let card: String = db.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('e2e4')",
            [],
            |row| row.get(0),
        )?;
        let (last, witnesses): (String, usize) = db.query_row(
            "SELECT max(line),count(*) FROM opening_reply_line WHERE card=?1",
            [&card],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(witnesses, 33);
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        db.execute("INSERT INTO learning VALUES(?1,3,2,?2,?2)", (&card, now - 86_400))?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        db.execute("UPDATE openings SET canonical_route=NULL WHERE id<>?1", [&last])?;
        queue_store::invalidate_saved_order(&db)?;
        prepare_test(&mut db, now)?;
        let entry = head(&db, &key)?.context("later authored witness must remain reachable")?;
        let pass: super::super::opening_pass::Pass =
            serde_json::from_str(entry.opening_pass.as_deref().context("no witnessed pass")?)?;
        assert_eq!(entry.card, card);
        assert_eq!(pass.line, last);
        assert_eq!(pass.route.moves, ["e2e4"]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_recaptures_after_deferring_an_opening_prefix_with_live_capture_offers() -> Result<()> {
        recapture_late_opening(false).await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn due_replacement_recaptures_later_regular_work_without_consuming_captures() -> Result<()> {
        recapture_late_opening(true).await
    }

    async fn recapture_late_opening(replace_due: bool) -> Result<()> {
        const INVALID_OPENINGS: i64 = 65;
        let root = tempfile::tempdir()?;
        let path = root.path().join("worker-witness-prefix.sqlite3");
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let mut db = Database::init(&path)?;
        let route = crate::chess::parse_gap_pgn("1. e4 *")?.main;
        let mut last = String::new();
        for index in 0..=INVALID_OPENINGS {
            last = crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
                name: format!("Authored repertoire {index}"),
                color: "white".into(),
                route: route.clone(),
                start_at: 0,
            }, None)?;
            db.execute(
                "INSERT INTO learning SELECT id,3,2,?2,?3 FROM active_cards WHERE repertoire_id=?1",
                (&last, now - 172_800, now - 86_400 + index),
            )?;
        }
        let card: String = db.query_row(
            "SELECT id FROM active_cards WHERE repertoire_id=?1", [&last], |r| r.get(0),
        )?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        db.execute(
            "WITH RECURSIVE capture(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM capture WHERE i<40)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             SELECT 'capture-'||i,'tactic','Capture','white',?1,'capture-'||i,json_array('e2e4'),1
             FROM capture",
            [crate::chess::fen(&crate::chess::position("")?)],
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        let last_ordinal: i64 = db.query_row(
            "SELECT ordinal FROM daily_due WHERE day=?1 AND card_id=?2",
            (&key, &card),
            |r| r.get(0),
        )?;
        assert_eq!(last_ordinal, INVALID_OPENINGS);
        db.execute("UPDATE openings SET canonical_route=NULL WHERE id<>?1", [&last])?;
        let due_head = day(&db, &key)?.unwrap().due_head;
        if replace_due {
            db.execute("UPDATE daily_clock SET coverage=coverage+1", [])?;
            let original = head(&db, &key)?.context("replacement must start from a current order")?;
            assert_ne!(original.card, card, "the eligible suffix has yet to reach the head");
        } else {
            queue_store::invalidate_saved_order(&db)?;
        }

        let writer = crate::writer::Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let worker = tokio::task::spawn_blocking({
            let worker_path = path.clone();
            move || super::super::run(&worker_path, writer, shutdown)
        });
        let verified = async {
            let read = Database::read(&path)?;
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let deferred: i64 = read.query_row(
                        "SELECT count(*) FROM study_order_route_defer",
                        [],
                        |r| r.get(0),
                    )?;
                    if deferred == INVALID_OPENINGS
                        && matches!(head(&read, &key), Ok(Some(entry)) if entry.card == card)
                    {
                        break Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.context("late opening did not recover while the capture offers remained unconsumed")??;
            let (deferred, selected): (i64, i64) = read.query_row(
                "SELECT (SELECT count(*) FROM study_order_route_defer),(SELECT selected FROM queue_state)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            ensure!((deferred, selected) == (INVALID_OPENINGS, 0),
                "expected {INVALID_OPENINGS} deferred openings and zero selections, got {deferred} and {selected}");
            ensure!(!replace_due || day(&read, &key)?.unwrap().due_head != due_head,
                "the eligible suffix must recover through the replacement Due consumer");
            Ok::<_, anyhow::Error>(())
        }.await;
        stop.send_replace(true);
        worker.await??;
        verified
    }

    #[test]
    fn fresh_and_persisted_opening_deferrals_produce_the_same_mix() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("route-defer-mix.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let line = crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
            name: "Unavailable opening".into(),
            color: "white".into(),
            route: crate::chess::parse_gap_pgn("1. e4 *")?.main,
            start_at: 0,
        }, None)?;
        db.execute(
            "INSERT INTO learning SELECT id,3,2,?1,?2 FROM active_cards",
            (now - 86_400, now - 60),
        )?;
        db.execute(
            "WITH RECURSIVE cards_needed(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM cards_needed WHERE i<8)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             SELECT 'tactic-'||i,'tactic','Fixture','white',?1,'position-'||i,json_array('e2e4')
             FROM cards_needed",
            [crate::chess::fen(&crate::chess::position("")?)],
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,3,2,?1,?2 FROM cards WHERE id IN ('tactic-1','tactic-2')",
            (now - 86_400, now - 60),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        db.execute(
            "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
             SELECT card_id,kind,availability_version,0,?1,100 FROM prepared_queue WHERE kind='opening'",
            [now],
        )?;
        db.execute("UPDATE openings SET canonical_route=NULL WHERE id=?1", [&line])?;
        let build = |db: &Connection| -> Result<Vec<(String, Option<i64>)>> {
            let mut input = capture(db, &key, None)?.unwrap();
            let (entries, complete, unavailable) = crate::daily_plan::complete_inline(input.build_ready(
                db, Instant::now() + super::super::READ_BUDGET, None, &super::super::Quantum::default(),
            ));
            assert!(!complete && unavailable);
            Ok(entries.into_iter().map(|entry| (entry.card, entry.balance)).collect())
        };
        let fresh = build(&db)?;
        assert_eq!(fresh.len(), 8);
        assert_eq!([fresh[0].0.as_str(), fresh[1].0.as_str()], ["tactic-1", "tactic-2"]);
        assert!(fresh.iter().all(|(_, balance)| balance.is_none()));
        db.execute(
            "INSERT INTO study_order_route_defer(day,card,availability,schedule,authoring)
             SELECT ?1,p.card_id,p.availability_version,p.schedule_version,c.authoring
             FROM prepared_queue p CROSS JOIN daily_clock c WHERE p.kind='opening'",
            [&key],
        )?;
        assert_eq!(build(&db)?, fresh);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_stops_reserving_an_unchanged_deferred_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("route-defer-worker.sqlite3");
        let mut db = Database::init(&path)?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        let line = crate::catalog::save_opening(&db, &crate::catalog::OpeningInput {
            name: "Temporarily invalid opening".into(),
            color: "white".into(),
            route: crate::chess::parse_gap_pgn("1. e4 *")?.main,
            start_at: 0,
        }, None)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        db.execute(
            "INSERT INTO learning SELECT id,3,2,?1,?2 FROM active_cards",
            (now - 86_400, now - 60),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        db.execute("UPDATE openings SET canonical_route=NULL WHERE id=?1", [&line])?;
        queue_store::invalidate_saved_order(&db)?;
        let writer = crate::writer::Writer::start(db, None)?;
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let worker = tokio::task::spawn_blocking({
            let worker_path = path.clone();
            let writer = writer.clone();
            move || super::super::run(&worker_path, writer, shutdown)
        });
        let verified = async {
            let read = Database::read(&path)?;
            let state = || -> Result<(i64, Option<i64>, bool)> {
                Ok(read.query_row(
                    "SELECT generation,required_stage,size=0 AND complete=0 AND opening_unavailable=1
                     AND EXISTS(SELECT 1 FROM study_order_route_defer WHERE day=?1)
                     FROM study_order_state",
                    [&key],
                    |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
                )?)
            };
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let current = state()?;
                    if current.2 {
                        break Ok::<_, anyhow::Error>(current);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await??;
            let beyond_cooldown = EMPTY_WITNESS_RETRY + Duration::from_millis(500);
            tokio::time::sleep(beyond_cooldown).await;
            let stable = state()?;
            tokio::time::sleep(beyond_cooldown).await;
            ensure!(state()? == stable, "the exhausted deferred basis must stop reserving stages");
            writer.foreground(move |db| {
                db.execute("UPDATE openings SET canonical_route=route WHERE id=?1", [&line])?;
                db.execute("UPDATE daily_clock SET authoring=authoring+1,openings=openings+1", [])?;
                Ok(())
            }).await?;
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if matches!(head(&read, &key), Ok(Some(entry)) if entry.kind == "opening") {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await?;
            Ok::<_, anyhow::Error>(())
        }.await;
        stop.send_replace(true);
        worker.await??;
        verified
    }

    #[test]
    fn changed_membership_between_capture_and_publication_rejects_stale_rows() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("queue.db"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        let (generation, revision) = reserve(&db, &key, true, false)?.unwrap();
        let mut input = capture(&db, &key, None)?.unwrap();
        let (entries, complete) = input.build();
        stage(&mut db, generation, &entries)?;
        db.execute("UPDATE new_opening_settings SET paused=1", [])?;
        db.execute("UPDATE new_opening_settings SET paused=0", [])?;
        assert!(!publish(
            &db,
            generation,
            revision,
            input.selected,
            &key,
            entries.len(),
            complete,
            false,
        )?);
        assert!(head(&db, &key).unwrap_err().is::<Preparing>());
        prepare_test(&mut db, now)?;
        assert!(head(&db, &key)?.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dirty_order_replacement_due_fences_mutations_during_worker_capture() -> Result<()> {
        use crate::{catalog, chess, opening_miss};
        use serde_json::json;
        use super::super::{Lane, turn};
        use crate::writer::Writer;

        for mutation in ["pause", "content", "miss", "hold", "ordinary_order"] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("replacement-fence.sqlite3");
            let mut db = Database::init(&path)?;
            let now = Utc::now().timestamp();
            let key = day_at(now)?;
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: "Opening for the captured window".into(),
                color: "white".into(),
                route: chess::parse_gap_pgn("1. e4 *")?.main,
                start_at: 0,
            }, None)?;
            let card: String = db.query_row("SELECT id FROM active_cards WHERE kind='opening'", [], |row| row.get(0))?;
            db.execute(
                "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
                 VALUES('due','tactic','Due','white',?1,'fixture',json_array('e2e4'))",
                [chess::fen(&chess::position("")?)],
            )?;
            db.execute(
                "INSERT INTO learning VALUES('due',5,3,?1,?1)",
                [now - 86400],
            )?;
            while !queue_store::seed_batch(&mut db)? {}
            super::super::prepare_test_day(&mut db, now)?;
            db.execute("UPDATE daily_clock SET coverage=coverage+1", [])?;
            db.execute("UPDATE study_order_state SET basis=NULL,captured_revision=NULL", [])?;
            let read_heads = |db: &Connection| -> Result<(i64, i64)> {
                Ok(db.query_row(
                    "SELECT d.due_head,s.head FROM daily_day d CROSS JOIN study_order_state s
                     WHERE d.day=(SELECT current_day FROM daily_clock)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            };
            let original = read_heads(&db)?;
            let writer = Writer::start(db, None)?;
            let (captured, captured_rx) = tokio::sync::oneshot::channel();
            let (resume, resume_rx) = tokio::sync::oneshot::channel();
            let work = tokio::task::spawn_blocking({
                let path = path.clone();
                let writer = writer.clone();
                move || {
                    HELD_DUE_CAPTURE.with(|hook| hook.replace(Some((captured, resume_rx))));
                    turn(&path, &writer, now, Lane::Due, &mut None)
                }
            });
            let captured = tokio::time::timeout(Duration::from_secs(5), captured_rx).await;
            if let Err(error) = captured {
                drop(resume);
                return Err(error).context("Required Due never captured the replacement Order");
            }
            captured?.context("Required Due returned before capturing the replacement Order")?;
            let changed = writer.foreground(move |db| {
                match mutation {
                    "pause" => {
                        let saved = queue_store::new_opening_settings(db)?;
                        let change = serde_json::from_value(json!({
                            "dataset": saved.dataset, "revision": saved.revision,
                            "paused": true, "ordering": saved.ordering,
                        }))?;
                        queue_store::save_new_opening_settings(db, change)?;
                    }
                    "content" => {
                        catalog::save_opening(db, &catalog::OpeningInput {
                            name: "Published while Order is capturing".into(),
                            color: "white".into(),
                            route: chess::parse_gap_pgn("1. d4 *")?.main,
                            start_at: 0,
                        }, None)?;
                    }
                    "miss" => {
                        let input = serde_json::from_value(json!({
                            "dataset": crate::db::dataset(db)?, "card_id": card,
                            "request_id": "12345678-1234-1234-1234-000000000001",
                            "source": {"kind":"manual","event_id":"12345678-1234-1234-1234-000000000002"},
                        }))?;
                        let preview = opening_miss::preview(db, input)?;
                        let command: opening_miss::Command = serde_json::from_value(preview["command"].clone())?;
                        let opening_miss::Prepared::Apply(apply) = command.prepare(db)? else {
                            anyhow::bail!("Fixture miss was not available");
                        };
                        apply.accept(db)?;
                    }
                    "hold" => queue_store::hold_card(db, &card, "opening", None)?,
                    "ordinary_order" => {
                        prepare_test(db, now)?;
                        let order = read_heads(db)?;
                        assert_eq!(order.0, original.0);
                        assert_ne!(order.1, original.1, "ordinary Order must publish while Due is held");
                    }
                    _ => unreachable!(),
                }
                Ok(())
            }).await;
            let _ = resume.send(());
            changed?;
            let replaced = work.await??;
            let db = Database::read(&path)?;
            if mutation == "ordinary_order" {
                assert!(replaced, "ordinary Order capture incorrectly retired Due's armed revision");
                assert_ne!(read_heads(&db)?.0, original.0);
                assert!(published_order(&db, &key)?.is_some());
                writer.close();
                continue;
            }
            assert!(!replaced, "{mutation} published the stale replacement heads");
            assert_eq!(read_heads(&db)?, original, "{mutation} partially changed a published head");
            drop(db);
            let replacement = tokio::task::block_in_place(|| {
                for _ in 0..4 {
                    turn(&path, &writer, now, Lane::Due, &mut None)?;
                    let db = Database::read(&path)?;
                    let heads = read_heads(&db)?;
                    if heads.0 != original.0 {
                        return Ok::<_, anyhow::Error>(heads);
                    }
                }
                anyhow::bail!("Replacement Due did not publish after {mutation}")
            })?;
            assert_ne!(replacement.1, original.1, "{mutation} replaced Due without Order");
            assert!(published_order(&Database::read(&path)?, &key)?.is_some());
            writer.close();
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn maximum_due_order_publication_records_foreground_answer_wait() -> Result<()> {
        use crate::{chess, review, study, study_store, writer::Writer};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        let dir = tempfile::tempdir()?;
        let mut db = Database::init(&dir.path().join("max-due-publication.sqlite3"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             VALUES('foreground','tactic','Tactic','white',?1,'fixture',json_array('e2e4'))",
            [chess::fen(&chess::position("")?)],
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        study_store::issue(&db, Some(("foreground", "tactic")))?;
        let issued = study_store::current(&db)?.context("Missing foreground tactic")?;
        let generation = super::super::reserve_due_generation(&mut db, &key)?
            .context("Missing replacement Due generation")?;
        let basis = super::super::DueBasis { generation, coverage: super::super::clock(&db)?.coverage };
        let revision = arm_replacement_capture(&db, &key, basis)?.context("Missing capture stamp")?;
        let selected = db.query_row("SELECT selected FROM queue_state", [], |row| row.get(0))?;
        let authoring = super::super::clock(&db)?.authoring;
        let mut template = serde_json::json!({
            "line": "line", "version": "version", "route": {"fen":"", "moves":["e2e4"]},
            "members": [], "balances": [], "padding": "",
        });
        let extra = 262_144 - serde_json::to_vec(&template)?.len();
        template["padding"] = serde_json::Value::String("x".repeat(extra));
        let opening_pass = serde_json::to_string(&template)?;
        assert_eq!(opening_pass.len(), 262_144);
        let entries: Vec<Entry> = (0..WINDOW).map(|ordinal| Entry {
            card: format!("witness-{ordinal}"),
            kind: "opening".into(),
            availability: 1,
            schedule: 1,
            affects_kind_order: true,
            balance: None,
            pending_after: None,
            pending_accepted_at: None,
            obligation: None,
            opening_retry: None,
        recall_generation: None,
            generation: 0,
            ordinal: 0,
            opening_pass: Some(opening_pass.clone()),
            opening_prepared: None,
            opening_singleton: None,
        }).collect();
        let (order_generation, order_revision) = reserve(&db, &key, true, false)?.context("Missing staged order")?;
        ensure!(order_revision == revision, "Order basis changed");
        stage(&mut db, order_generation, &entries)?;
        let publication = DuePublication {
            generation: order_generation, basis, key, revision, selected, captured_size: 0, entries,
            complete: false, opening_unavailable: false,
            witnesses: WitnessRecovery {
                retry_scan_pending: false,
                paused: Vec::new(),
                pause_epoch: None,
                authoring: Some(authoring),
                missing: (0..DEFER_BATCH).map(|i| (format!("missing-{i}"), 1, 1)).collect(),
            },
        };
        let writer = Writer::start(db, None)?;
        let (claimed, wait_for_claim) = tokio::sync::oneshot::channel();
        let (answer_queued, release) = std::sync::mpsc::channel();
        let replacement = writer.submit(true, move |db| {
            claimed.send(()).map_err(|_| anyhow::anyhow!("Missing publication observer"))?;
            release.recv_timeout(Duration::from_secs(2))?;
            let before = db.total_changes();
            let steps = Arc::new(AtomicUsize::new(0));
            let meter = steps.clone();
            db.progress_handler(100, Some(move || {
                meter.fetch_add(100, Relaxed);
                false
            }));
            DUE_COMMIT_STARTED.set(None);
            let started = Instant::now();
            let result = publication.publish(db);
            let finished = Instant::now();
            db.progress_handler(0, None::<fn() -> bool>);
            ensure!(result?, "Maximum-sized replacement was not published");
            let commit = DUE_COMMIT_STARTED.take().context("Missing commit timestamp")?;
            let (deferrals, ready_and_woken) = db.query_row(
                "SELECT (SELECT count(*) FROM study_order_route_defer WHERE day=?1),
                        basis=revision AND head=(SELECT generation FROM study_order_witness_progress)
                 FROM study_order_state WHERE singleton=1",
                [&publication.key],
                |row| Ok((row.get::<_, usize>(0)?, row.get::<_, bool>(1)?)),
            )?;
            assert_eq!((deferrals, ready_and_woken), (DEFER_BATCH, true));
            Ok((commit - started, finished - commit, steps.load(Relaxed), db.total_changes() - before))
        })?;
        tokio::time::timeout(Duration::from_secs(2), wait_for_claim).await??;
        let enqueued = Instant::now();
        let answer = writer.submit(false, move |db| {
            let started = Instant::now();
            let receipt = review::answer(db, study::AnswerIntentV1 {
                attempt: issued.attempt,
                dataset: issued.dataset,
                action: study::AnswerAction::Play("e2e4".into()),
            })?;
            Ok((started - enqueued, started.elapsed(), serde_json::to_value(receipt)?))
        });
        answer_queued.send(())?;
        let (sql, commit, steps, writes) = replacement.wait().await?;
        let (queue_wait, answer_handling, receipt) = answer?.wait().await?;
        eprintln!(
            "16 MiB Due/Order: apply {sql:?}, commit {commit:?}, about {steps} SQL VM steps, {writes} writes; foreground Answer queue wait {queue_wait:?}, handling {answer_handling:?}"
        );
        assert_eq!(receipt["rating"], "Good");
        assert_eq!(writes, DUE_PUBLICATION_WRITE_LIMIT);
        assert!(queue_wait < Duration::from_secs(1), "foreground wait was {queue_wait:?}");
        writer.close();
        Ok(())
    }

    #[test]
    fn reserving_optional_rank_leaves_required_order_publishable() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("queue.db"))?;
        let now = Utc::now().timestamp();
        let key = day_at(now)?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        let (required, revision) = reserve(&db, &key, true, false)?.unwrap();
        let mut input = capture(&db, &key, None)?.unwrap();
        let (entries, complete) = input.build();
        let (forecast, _) = reserve(&db, &key, true, true)?.unwrap();
        assert_ne!(required, forecast);
        stage(&mut db, required, &entries)?;
        assert!(publish(
            &db,
            required,
            revision,
            input.selected,
            &key,
            entries.len(),
            complete,
            false,
        )?);
        assert!(head(&db, &key)?.is_none());
        Ok(())
    }

    #[test]
    fn expired_replacement_capture_does_not_reserve_either_stage() -> Result<()> {
        let writer = crate::writer::Writer::start(Connection::open_in_memory()?, None)?;
        let (_running, stop) = tokio::sync::watch::channel(false);
        let missing = std::path::Path::new("unavailable");
        let expired = StagedOrder::stage(
            missing, Preparation::Forecast(&writer, None), "2000-01-01", 1, Instant::now(),
        );
        assert!(expired.err().expect("expired opening capture").is::<Preparing>());
        let expired = crate::daily_plan::complete_inline(replace_due(
            missing, Preparation::Required(&writer, &stop), "2000-01-01".into(),
            1, 1, Instant::now(), &super::super::Quantum::default(),
        ));
        assert!(expired.err().expect("expired due capture").is::<Preparing>());
        Ok(())
    }

    #[test]
    fn variable_width_queue_rows_share_the_capture_budget() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let mut statement =
            db.prepare("SELECT 'known-id', 'tactic' UNION ALL SELECT 'next-id', 'opening'")?;
        let mut rows = statement.query([])?;
        let mut remaining = std::mem::size_of::<Pending>() + "known-id".len() + "tactic".len();
        charge_capture(rows.next()?.unwrap(), &mut remaining)?;
        assert_eq!(remaining, 0);
        assert!(charge_capture(rows.next()?.unwrap(), &mut remaining).is_err());
        Ok(())
    }

    #[test]
    fn immediate_and_ordinary_planning_skip_unrelated_catalog_growth() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };

        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("immediate-index.sqlite3"))?;
        let now = Utc::now().timestamp();
        db.execute("UPDATE new_opening_settings SET tactic_limit=1", [])?;
        db.execute_batch(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,tactic_captured)
             VALUES ('ordinary','tactic','Ordinary','white','fixture','p','[]',0),
                    ('captured','tactic','Captured','white','fixture','q','[]',1);",
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        let day = day(&db, &day_at(now)?)?.unwrap();
        let measure = |db: &Connection| -> Result<usize> {
            let version = super::super::clock(db)?.tactics;
            db.flush_prepared_statement_cache();
            let steps = Arc::new(AtomicUsize::new(0));
            let count = steps.clone();
            db.progress_handler(
                1,
                Some(move || {
                    count.fetch_add(1, Relaxed);
                    false
                }),
            );
            let mut remaining = super::super::CAPTURE_BYTES;
            let immediate = crate::daily_plan::complete_inline(read_immediate(
                db, &day.key, &mut remaining, &super::super::Quantum::default(),
            ));
            let ordinary = super::super::tactic_draft(db, &day, version);
            db.progress_handler(0, None::<fn() -> bool>);
            assert_eq!(
                immediate?
                    .iter()
                    .map(|entry| entry.card.as_str())
                    .collect::<Vec<_>>(),
                ["captured"]
            );
            assert_eq!(
                ordinary?
                    .selected
                    .iter()
                    .map(|(choice, _)| choice.card.as_str())
                    .collect::<Vec<_>>(),
                ["ordinary"]
            );
            Ok(steps.load(Relaxed))
        };
        let before = measure(&db)?;
        db.execute_batch(
            "WITH RECURSIVE rows(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM rows WHERE n<10000)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             SELECT printf('zz-ordinary-%05d',n),'tactic',CAST(x'ff' AS TEXT),'white','fixture','p','[]'
             FROM rows;",
        )?;
        let limit = before + 50;
        let after = measure(&db)?;
        assert!(
            after <= limit,
            "planning grew from {before} to {after} SQLite VM steps"
        );
        let tx = db.transaction()?;
        tx.execute_batch(
            "DROP INDEX prepared_immediate_tactic;
             CREATE INDEX prepared_immediate_tactic ON prepared_queue(availability_version,card_id);",
        )?;
        let negative = measure(&tx)?;
        assert!(
            negative > limit,
            "an unfiltered index must fail the same work limit"
        );
        tx.rollback()?;
        assert!(measure(&db)? <= limit);
        eprintln!(
            "Immediate and ordinary plan capture: {before} VM steps before growth, {after} after growth, {negative} without the index predicate."
        );
        Ok(())
    }

    #[test]
    fn bounded_window_refills_without_returning_false_empty() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut db = Database::init(&temp.path().join("queue.db"))?;
        let now = Utc::now().timestamp();
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<=?1)
             INSERT INTO cards(id,kind,title,color,fen,position_id,answers)
             SELECT printf('card%05d',i),'tactic','Due','white',?2,printf('card%05d',i),'[\"e2e4\"]'
             FROM n",
            (WINDOW, crate::chess::fen(&crate::chess::position("")?)),
        )?;
        db.execute(
            "INSERT INTO learning SELECT id,1,1,?1,?1 FROM cards",
            [now - 1],
        )?;
        let day = day_at(now)?;
        crate::games::test_puzzle_game(&db, "backlog-game", Some(&day))?;
        db.execute(
            "INSERT INTO cards(id,kind,title,color,fen,position_id,answers,source_game_id,source_ply)
             VALUES('game-backlog','tactic','Game','white',?1,'game-backlog','[\"e2e4\"]','backlog-game',0)",
            [crate::chess::fen(&crate::chess::position("")?)],
        )?;
        crate::catalog::publish_game_puzzle_day(&db, "game-backlog", Some(day.parse()?))?;
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        for index in 1..=WINDOW {
            let selection = queue_store::select(&db, now)?.unwrap();
            assert_eq!(selection.card, format!("card{index:05}"));
            queue_store::finish(&db, selection.work, true, now)?;
            if index == REFILL_THRESHOLD - 1 {
                assert!(!needs_plan(&db, &day)?);
            } else if index == REFILL_THRESHOLD {
                assert!(needs_plan(&db, &day)?, "request refill while the old order still offers its next entry");
                assert_eq!(head(&db, &day)?.unwrap().card, format!("card{:05}", index + 1));
            }
        }
        assert!(queue_store::select(&db, now).unwrap_err().is::<Preparing>());
        prepare_test(&mut db, now)?;
        prune(&db)?;
        let retained: usize =
            db.query_row("SELECT count(*) FROM study_order_entry", [], |row| {
                row.get(0)
            })?;
        assert_eq!(retained, 2, "one cleanup turn must reclaim the old window");
        let selection = queue_store::select(&db, now)?.unwrap();
        assert_eq!(selection.card, format!("card{:05}", WINDOW + 1));
        queue_store::finish(&db, selection.work, true, now)?;
        let game = queue_store::select(&db, now)?.expect("backlog follows the final regular target");
        assert_eq!(game.card, "game-backlog");
        db.execute(
            "INSERT INTO learning VALUES(?1,1,1,?2,?3)",
            (&game.card, now, now + 86_400),
        )?;
        queue_store::finish(&db, game.work, true, now)?;
        prepare_test(&mut db, now)?;
        assert!(queue_store::select(&db, now)?.is_none());
        Ok(())
    }
}
