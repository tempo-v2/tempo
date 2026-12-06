//! Queue's bounded published order. Only the background builder reads lane policy.
use super::{Day, Preparation, Preparing, day, day_at, ready_work};
use crate::{
    daily_plan::{self, Group},
    queue_store,
};
use anyhow::{Context, Result, ensure};
use chrono::{NaiveDate, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::{collections::VecDeque, time::Instant};

const WINDOW: usize = 64;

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
    Ok(db
        .query_row(
            "SELECT head,cursor<size,complete,opening_unavailable,size=0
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
        .optional()?)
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
    pub generation: i64,
    pub ordinal: i64,
    pub opening_pass: Option<String>,
    pub mix_before: Option<(i64, i64, i64)>,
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
    if cursor == size {
        ensure!(complete, Preparing);
        return Ok(None);
    }
    let entry = db.query_row(
        "SELECT card,kind,availability,schedule,balance,pending_after,pending_accepted_at,obligation,opening_pass,affects_kind_order FROM study_order_entry
         WHERE generation=?1 AND ordinal=?2",
        (generation,cursor), |r| Ok(Entry { card:r.get(0)?, kind:r.get(1)?, availability:r.get(2)?,
            schedule:r.get(3)?, balance:r.get(4)?, pending_after:r.get(5)?, pending_accepted_at:r.get(6)?,
            obligation:r.get(7)?, generation, ordinal:cursor, opening_pass:r.get(8)?, affects_kind_order:r.get(9)?, mix_before:None }),
    ).optional()?.ok_or(Preparing)?;
    Ok(Some(entry))
}

pub(crate) fn invalidate_head(db: &Connection, entry: &Entry) -> Result<()> {
    db.execute(
        "UPDATE study_order_state SET basis=NULL,revision=revision+1
         WHERE singleton=1 AND head=?1 AND cursor=?2 AND basis=revision",
        (entry.generation, entry.ordinal),
    )?;
    Ok(())
}

pub(crate) fn advance(db: &Connection, key: &str, entry: &Entry) -> Result<()> {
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
    review: [VecDeque<Entry>; 2],
    intro: [VecDeque<Entry>; 2],
    immediate: VecDeque<Entry>,
    pending: VecDeque<Pending>,
    tactic_pending: VecDeque<Pending>,
    day: Day,
    remaining: usize,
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
        generation: 0,
        ordinal: 0,
        opening_pass: None,
        mix_before: None,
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

fn read_lane(
    db: &Connection,
    day: &Day,
    kind: &str,
    review: bool,
    remaining: &mut usize,
) -> Result<VecDeque<Entry>> {
    let (sql, generation) = if review {
        (
            "SELECT d.card_id,d.kind,p.availability_version,p.schedule_version
          FROM daily_due d CROSS JOIN prepared_queue p ON p.card_id=d.card_id
          WHERE d.day=?1 AND d.kind=?2 AND d.generation=?3 AND p.active=1 AND p.reserved=0
            AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
            AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
            AND p.schedule_version=d.schedule_version ORDER BY d.ordinal LIMIT ?4",
            day.due_head,
        )
    } else {
        ("SELECT n.card_id,n.kind,p.availability_version,p.schedule_version
          FROM daily_new n CROSS JOIN prepared_queue p ON p.card_id=n.card_id
          WHERE n.day=?1 AND n.kind=?2 AND n.generation=?3 AND n.committed=0 AND n.waiting=0
            AND p.active=1 AND p.reserved=0 AND p.due_at IS NULL AND p.tactic_source IS NULL
            AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
            AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
            AND p.availability_version=n.availability_version ORDER BY n.ordinal,n.card_id LIMIT ?4",
            Some(day.head(kind)))
    };
    let mut statement = db.prepare_cached(sql)?;
    let mut rows = statement.query((&day.key, kind, generation, WINDOW + 1))?;
    let mut entries = VecDeque::new();
    while let Some(value) = rows.next()? {
        charge_capture(value, remaining)?;
        entries.push_back(row(value)?);
    }
    Ok(entries)
}

fn capture(
    db: &Connection,
    key: &str,
    replacement: Option<LaneReplacement>,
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
    if let Some(scope) = super::focus::scope(db, key)? {
        let ready = day.openings_ready(&super::clock(db)?)
            && super::pending_unlock(db, day.opening_head)?.is_none();
        let intro = if ready && !day.opening_paused && day.opening_limit > 0 {
            read_lane(db, &day, "opening", false, &mut remaining)?
        } else {
            VecDeque::new()
        };
        let pending = read_pending(db, &day, ready, false, false, Some(&scope), &mut remaining)?;
        return Ok(Some(Input {
            revision,
            key: key.to_owned(),
            selected,
            last,
            balance: day.mix_balance,
            reviews: 0,
            introductions: intro.len() as i64,
            lanes_ready: ready,
            focus: Some(scope),
            review: [VecDeque::new(), VecDeque::new()],
            intro: [intro, VecDeque::new()],
            immediate: VecDeque::new(),
            pending,
            tactic_pending: VecDeque::new(),
            day,
            remaining,
        }));
    }
    let work = ready_work(db, &day)?;
    let immediate = read_immediate(db, &day.key, &mut remaining)?;
    let pending = read_pending(
        db,
        &day,
        work.openings,
        work.tactics,
        false,
        None,
        &mut remaining,
    )?;
    let tactic_pending = read_pending(db, &day, false, work.tactics, true, None, &mut remaining)?;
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
        review: [
            read_lane(db, &day, "opening", true, &mut remaining)?,
            read_lane(db, &day, "tactic", true, &mut remaining)?,
        ],
        intro: [
            if work.openings {
                read_lane(db, &day, "opening", false, &mut remaining)?
            } else {
                VecDeque::new()
            },
            if work.tactics {
                read_lane(db, &day, "tactic", false, &mut remaining)?
            } else {
                VecDeque::new()
            },
        ],
        immediate,
        pending,
        tactic_pending,
        day,
        remaining,
    }))
}

fn read_immediate(db: &Connection, day: &str, remaining: &mut usize) -> Result<VecDeque<Entry>> {
    let mut entries = VecDeque::new();
    let mut captured = db.prepare_cached(
        "SELECT card_id,kind,availability_version,schedule_version
         FROM prepared_queue INDEXED BY prepared_immediate_tactic
         WHERE active=1 AND reserved=0 AND due_at IS NULL
           AND tactic_source='captured' AND tactic_hold_until IS NULL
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
        let mut candidates = Vec::new();
        for date in first.iter_days().take(super::GAME_PUZZLE_DAYS as usize) {
            let mut rows = games.query((date.to_string(), capacity))?;
            while let Some(value) = rows.next()? {
                charge_capture(value, remaining)?;
                let mut entry = row(value)?;
                entry.affects_kind_order = false;
                candidates.push(entry);
            }
        }
        candidates
            .sort_unstable_by(|a, b| (a.availability, &a.card).cmp(&(b.availability, &b.card)));
        entries.extend(candidates.into_iter().take(capacity));
    }
    Ok(entries)
}

fn read_pending(
    db: &Connection,
    day: &Day,
    openings: bool,
    tactics: bool,
    tactic_only: bool,
    focus: Option<&super::focus::Scope>,
    remaining: &mut usize,
) -> Result<VecDeque<Pending>> {
    let (pending_source, scope_filter) = match focus {
        Some(scope) if scope.line.is_some() => (
            "json_each(?9) member CROSS JOIN queue_pending q ON q.card_id=member.value",
            "q.kind='opening' AND q.opening_focus=?8 AND",
        ),
        Some(_) => (
            "queue_pending q INDEXED BY queue_opening_focus_pending",
            "q.opening_focus=?8 AND q.kind='opening' AND EXISTS(
             SELECT 1 FROM active_opening_position c WHERE (c.repertoire_id,c.color,c.id)=(?9,?10,q.card_id)) AND",
        ),
        None if tactic_only => (
            "queue_pending q INDEXED BY queue_tactic_pending_order",
            "q.kind='tactic' AND",
        ),
        None => ("queue_pending q INDEXED BY queue_pending_order", ""),
    };
    let sql = format!(
        "SELECT q.card_id,q.kind,p.availability_version,p.schedule_version,q.available_after,
          EXISTS(SELECT 1 FROM daily_due d WHERE d.day=?1 AND d.generation=?2 AND d.card_id=q.card_id),
          EXISTS(SELECT 1 FROM daily_new n WHERE n.day=?1 AND n.kind=q.kind
            AND n.generation=CASE q.kind WHEN 'opening' THEN ?3 ELSE ?4 END
            AND CASE q.kind WHEN 'opening' THEN ?5 ELSE ?6 END
            AND n.committed=0 AND n.waiting=0 AND n.card_id=q.card_id AND p.tactic_source IS NULL),
          q.accepted_at,q.obligation,
          (p.tactic_source IS NULL OR p.due_at IS NOT NULL)
         FROM {pending_source}
         CROSS JOIN prepared_queue p ON p.card_id=q.card_id
         WHERE {scope_filter} p.active=1 AND p.availability_version=q.availability
           AND (p.kind='tactic' OR EXISTS(SELECT 1 FROM active_cards WHERE id=p.card_id))
            AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id AND (h.until_day IS NULL OR h.until_day>?1))
         ORDER BY q.available_after,q.accepted_at,q.card_id LIMIT ?7",
    );
    let mut pending_stmt = db.prepare_cached(&sql)?;
    let mut params: Vec<&dyn rusqlite::ToSql> = vec![
        &day.key,
        &day.due_head,
        &day.opening_head,
        &day.tactic_head,
        &openings,
        &tactics,
        &(WINDOW + 1),
    ];
    let exact_cards;
    let request;
    if let Some(scope) = focus {
        request = super::focus::active_request(db, &day.key)?.context(Preparing)?;
        params.push(&request);
        if scope.line.is_some() {
            let cards = scope.cards(db)?;
            exact_cards = serde_json::to_string(
                &cards
                    .iter()
                    .filter(|entry| entry.teachable)
                    .map(|entry| &entry.card)
                    .collect::<Vec<_>>(),
            )?;
            params.push(&exact_cards);
        } else {
            params.extend([&scope.repertoire as &dyn rusqlite::ToSql, &scope.color]);
        }
    }
    let mut pending_rows = pending_stmt.query(rusqlite::params_from_iter(params))?;
    let mut pending = VecDeque::new();
    while let Some(value) = pending_rows.next()? {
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
            return self.lanes_ready.then(|| self.pop_pending()).flatten();
        }
        if self
            .pending
            .front()
            .is_some_and(|pending| pending.after <= selected)
        {
            return self.pop_pending();
        }
        // Game archive backfills can be much larger than a day of regular
        // work. Alternate opportunities using the persisted selection count.
        if selected % 2 == 0
            && let Some(entry) = self.immediate.pop_front()
        {
            return Some(entry);
        }
        let (preferred, balance) =
            daily_plan::mix(&self.key, self.balance, self.reviews, self.introductions);
        let first = usize::from(self.last.as_deref() == Some("opening"));
        for group in [preferred, preferred.other()] {
            let (lanes, count) = match group {
                Group::Review => (&mut self.review, &mut self.reviews),
                Group::Introduction => (&mut self.intro, &mut self.introductions),
            };
            for kind in [first, 1 - first] {
                if let Some(mut entry) = lanes[kind].pop_front() {
                    *count -= 1;
                    self.balance = if group == preferred { balance } else { 0 };
                    entry.balance = Some(self.balance);
                    return Some(entry);
                }
            }
        }
        if let Some(entry) = self.immediate.pop_front() {
            return Some(entry);
        }
        if self.lanes_ready {
            self.pop_pending()
        } else {
            None
        }
    }

    fn build_ready(
        &mut self,
        db: &Connection,
        deadline: Instant,
        stop: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> (Vec<Entry>, bool, bool) {
        let pending = std::mem::take(&mut self.tactic_pending);
        let mut tactics = Self {
            revision: self.revision,
            key: self.key.clone(),
            selected: self.selected,
            last: self.last.clone(),
            balance: self.balance,
            reviews: self.review[1].len() as i64 + pending.iter().map(|p| p.review).sum::<i64>(),
            introductions: self.intro[1].len() as i64
                + pending.iter().map(|p| p.intro).sum::<i64>(),
            lanes_ready: false,
            focus: self.focus.clone(),
            review: [VecDeque::new(), self.review[1].clone()],
            intro: [VecDeque::new(), self.intro[1].clone()],
            immediate: self.immediate.clone(),
            pending,
            tactic_pending: VecDeque::new(),
            day: self.day.clone(),
            remaining: self.remaining,
        };
        // Only the opening lane requires authored routes. A failed projection
        // still publishes the ready tactic lane from the captured basis.
        let (mut entries, complete) = self.build();
        let group_deadline = deadline
            .checked_sub(std::time::Duration::from_millis(100))
            .unwrap_or(deadline);
        super::limit_capture(db, group_deadline, stop);
        let opening_result = super::opening_pass::prepare(
            db,
            &self.day,
            self.focus.as_ref(),
            &mut entries,
            self.selected,
            &mut self.remaining,
            group_deadline,
        );
        db.progress_handler(0, None::<fn() -> bool>);
        match opening_result {
            Ok(()) => (entries, complete, false),
            Err(_) if self.focus.is_some() => (Vec::new(), false, true),
            Err(_) => (tactics.build().0, false, true),
        }
    }

    fn build(&mut self) -> (Vec<Entry>, bool) {
        let mut entries = Vec::with_capacity(WINDOW);
        while entries.len() < WINDOW {
            let mix_before = (self.balance, self.reviews, self.introductions);
            let Some(mut entry) = self.choose(self.selected + entries.len() as i64) else {
                return (entries, self.lanes_ready);
            };
            entry.mix_before = Some(mix_before);
            if entry.affects_kind_order {
                self.last = Some(entry.kind.clone());
            }
            entries.push(entry);
        }
        (entries, false)
    }
}

fn needs_plan(db: &Connection, key: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT head IS NULL OR day IS NOT ?1 OR basis IS NOT revision OR grouped_ready=0
             OR authored_prefix_ready=0
             OR (cursor=size AND complete=0)
         FROM study_order_state WHERE singleton=1",
        [key],
        |row| row.get(0),
    )?)
}

fn reserve(
    db: &Connection,
    key: &str,
    replace_lane: bool,
    forecast: bool,
) -> Result<Option<(i64, i64)>> {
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
              OR (cursor=size AND complete=0))
         RETURNING generation,revision",
            (key, replace_lane, forecast),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

fn stage(db: &mut Connection, generation: i64, entries: &[Entry]) -> Result<()> {
    let tx = db.transaction()?;
    {
        let mut insert = tx.prepare_cached(
            "INSERT INTO study_order_entry VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        )?;
        for (ordinal, entry) in entries.iter().enumerate() {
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
                entry.affects_kind_order
            ])?;
        }
    }
    tx.commit()?;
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
    Ok(db.execute(
        "UPDATE study_order_state SET head=?1,basis=?2,day=?3,cursor=0,size=?4,complete=?5,
             opening_unavailable=?7,grouped_ready=1,authored_prefix_ready=1
         WHERE singleton=1 AND (required_stage IS ?1 OR forecast_stage IS ?1) AND revision=?2
         AND (SELECT current_day FROM daily_clock)=?3
         AND (SELECT selected FROM queue_state WHERE singleton=1)=?6
         AND (SELECT count(*) FROM study_order_entry WHERE generation=?1)=?4",
        params![
            generation,
            revision,
            key,
            size,
            complete,
            selected,
            opening_unavailable
        ],
    )? == 1)
}

pub(super) fn prune(db: &Connection) -> Result<()> {
    db.execute(
        "DELETE FROM study_order_entry WHERE (generation,ordinal) IN (
           SELECT generation,ordinal FROM study_order_entry
           WHERE generation < (SELECT generation FROM study_order_state)
             AND generation IS NOT (SELECT head FROM study_order_state)
             AND generation IS NOT (SELECT required_stage FROM study_order_state)
             AND generation IS NOT (SELECT forecast_stage FROM study_order_state)
           ORDER BY generation,ordinal LIMIT ?1)",
        [WINDOW],
    )?;
    Ok(())
}

pub(super) fn prepare(
    db: &Connection,
    preparation: Preparation<'_>,
    key: &str,
    read_deadline: Instant,
    deadline: Instant,
) -> Result<bool> {
    if !needs_plan(db, key)? {
        return Ok(false);
    }
    let reserve_key = key.to_owned();
    let Some((generation, revision)) =
        preparation.write(deadline, move |db| reserve(db, &reserve_key, false, false))?
    else {
        return Ok(false);
    };
    let tx = db.unchecked_transaction()?;
    let input = capture(&tx, key, None)?;
    let Some(mut input) = input.filter(|input| input.revision == revision) else {
        return Ok(false);
    };
    let (entries, complete, opening_unavailable) =
        input.build_ready(&tx, read_deadline, preparation.shutdown());
    tx.commit()?;
    ensure!(Instant::now() < read_deadline, Preparing);
    let size = entries.len();
    let selected = input.selected;
    preparation.write(deadline, move |db| stage(db, generation, &entries))?;
    let key = key.to_owned();
    preparation.write(deadline, move |db| {
        if day_at(Utc::now().timestamp())? == key {
            publish(
                db,
                generation,
                revision,
                selected,
                &key,
                size,
                complete,
                opening_unavailable,
            )?;
        }
        prune(db)?;
        Ok(())
    })?;
    Ok(!opening_unavailable || size != 0)
}

#[cfg(test)]
pub(crate) fn prepare_test(db: &mut Connection, now: i64) -> Result<()> {
    let key = day_at(now)?;
    let Some((generation, revision)) = reserve(db, &key, false, false)? else {
        return Ok(());
    };
    let Some(mut input) = capture(db, &key, None)? else {
        return Ok(());
    };
    assert_eq!(revision, input.revision);
    let (entries, complete, opening_unavailable) =
        input.build_ready(db, Instant::now() + super::READ_BUDGET, None);
    stage(db, generation, &entries)?;
    publish(
        db,
        generation,
        input.revision,
        input.selected,
        &key,
        entries.len(),
        complete,
        opening_unavailable,
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum LaneReplacement {
    Opening(i64),
    Due(i64),
}

pub(super) struct StagedOrder {
    revision: i64,
    selected: i64,
    generation: i64,
    size: usize,
    complete: bool,
    due_size: Option<(i64, i64)>,
    opening_unavailable: bool,
}

impl StagedOrder {
    pub(super) fn stage(
        path: &std::path::Path,
        preparation: Preparation<'_>,
        key: &str,
        replacement: LaneReplacement,
        deadline: Instant,
    ) -> Result<Option<Self>> {
        let capture_deadline = deadline.min(Instant::now() + super::READ_BUDGET);
        ensure!(Instant::now() < capture_deadline, Preparing);
        let forecast = matches!(preparation, Preparation::Forecast(..));
        let reserve_key = key.to_owned();
        let Some((generation, revision)) = preparation.write(capture_deadline, move |db| {
            reserve(db, &reserve_key, true, forecast)
        })?
        else {
            return Ok(None);
        };
        let db = super::capture_before(path, capture_deadline, preparation.shutdown())?;
        let tx = db.unchecked_transaction()?;
        let input = capture(&tx, key, Some(replacement))?;
        let due_size = if let LaneReplacement::Due(head) = replacement {
            Some((head, staged_due_size(&tx, key, head)?))
        } else {
            None
        };
        let Some(mut input) = input.filter(|input| input.revision == revision) else {
            return Ok(None);
        };
        let (entries, complete, opening_unavailable) =
            input.build_ready(&tx, capture_deadline, preparation.shutdown());
        tx.commit()?;
        ensure!(Instant::now() < capture_deadline, Preparing);
        let size = entries.len();
        let selected = input.selected;
        preparation.write(deadline, move |db| stage(db, generation, &entries))?;
        Ok(Some(Self {
            revision,
            selected,
            generation,
            size,
            complete,
            due_size,
            opening_unavailable,
        }))
    }

    pub(super) fn current(&self, db: &Connection, key: &str) -> Result<bool> {
        if let Some((generation, captured)) = self.due_size
            && staged_due_size(db, key, generation)? != captured
        {
            return Ok(false);
        }
        Ok(db.query_row(
            "SELECT (required_stage IS ?1 OR forecast_stage IS ?1) AND revision=?2 AND
                (SELECT selected FROM queue_state WHERE singleton=1)=?3
             FROM study_order_state WHERE singleton=1",
            (self.generation, self.revision, self.selected),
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
            publish(
                db,
                self.generation,
                revision,
                self.selected,
                key,
                self.size,
                self.complete,
                self.opening_unavailable,
            )?,
            Preparing
        );
        Ok(())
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
        for (replacement, preparation) in [
            (
                LaneReplacement::Opening(1),
                Preparation::Forecast(&writer, None),
            ),
            (
                LaneReplacement::Due(1),
                Preparation::Required(&writer, &stop),
            ),
        ] {
            let result = StagedOrder::stage(
                std::path::Path::new("unavailable"),
                preparation,
                "2000-01-01",
                replacement,
                Instant::now(),
            );
            assert!(result.err().expect("expired capture").is::<Preparing>());
        }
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
            let immediate = read_immediate(db, &day.key, &mut remaining);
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
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        for index in 1..=WINDOW {
            let selection = queue_store::select(&db, now)?.unwrap();
            assert_eq!(selection.card, format!("card{index:05}"));
            queue_store::finish(&db, selection.work, true, now)?;
        }
        assert!(queue_store::select(&db, now).unwrap_err().is::<Preparing>());
        prepare_test(&mut db, now)?;
        prune(&db)?;
        let retained: usize =
            db.query_row("SELECT count(*) FROM study_order_entry", [], |row| {
                row.get(0)
            })?;
        assert_eq!(retained, 1, "one cleanup turn must reclaim the old window");
        let selection = queue_store::select(&db, now)?.unwrap();
        assert_eq!(selection.card, format!("card{:05}", WINDOW + 1));
        queue_store::finish(&db, selection.work, true, now)?;
        assert!(queue_store::select(&db, now)?.is_none());
        Ok(())
    }
}
