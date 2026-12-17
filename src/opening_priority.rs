//! Durable opening goals and a bounded resolver over compiled authored routes.
use crate::daily_plan::Prerequisites;
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
};

const ACTIVE: &str = "('preparing','pending','blocked')";
pub const ROOTS: usize = 64;
const MAX_CARDS: usize = 4096;
const MAX_ALTERNATIVES: usize = 8192;
const MAX_PREFIX_CAPTURE_BYTES: usize = 32 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    pub(crate) static PRIORITY_PROOF_FIXTURE: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>> =
        const { std::cell::RefCell::new(None) };
    pub(crate) static PRIORITY_TEST_BUDGET: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static PRIORITY_TEST_EXPIRIES: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn priority_proof_fixture_step() {
    PRIORITY_PROOF_FIXTURE.with(|fixture| {
        if let Some(steps) = fixture.borrow().as_ref()
            && steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 150
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    });
}

pub fn join(db: &Connection, card: &str, reply_epoch: i64) -> Result<(i64, bool)> {
    if let Some(goal) = active_goal(db, card, reply_epoch)? {
        return Ok((goal, false));
    }
    let id = db.query_row(
        "INSERT INTO opening_priority(target,reply_epoch) VALUES(?1,?2) RETURNING id",
        (card, reply_epoch),
        |r| r.get(0),
    )?;
    invalidate(db)?;
    Ok((id, true))
}

fn active_goal(db: &Connection, card: &str, reply_epoch: i64) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            &format!(
                "SELECT id FROM opening_priority
         WHERE target=?1 AND reply_epoch=?2 AND reply_epoch>=0 AND game_line IS NULL AND state IN {ACTIVE}"
            ),
            (card, reply_epoch),
            |r| r.get(0),
        )
        .optional()?)
}

fn invalidate(db: &Connection) -> Result<()> {
    db.execute(
        "UPDATE daily_clock SET priority=priority+1,openings=openings+1",
        [],
    )?;
    Ok(())
}

pub fn cancel(db: &Connection, id: i64) -> Result<()> {
    if db.execute(
        &format!(
            "UPDATE opening_priority SET state='cancelled',summary=NULL
         WHERE id=?1 AND state IN {ACTIVE}"
        ),
        [id],
    )? != 0
    {
        db.execute(
            "UPDATE daily_clock SET priority=priority+1,openings=openings+1",
            [],
        )?;
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Basis {
    pub dataset: String,
    pub day: String,
    pub openings: i64,
    pub authoring: i64,
    pub introduction_reset: i64,
    pub priority: i64,
    pub commitments: i64,
    pub paused: bool,
    #[serde(default)]
    pub allowance: usize,
}

impl Basis {
    pub fn current(db: &Connection) -> Result<Option<Self>> {
        Ok(db
            .query_row(
                "SELECT m.dataset,d.day,c.openings,c.priority,d.commitments,s.paused,c.authoring,c.introduction_reset,d.opening_limit+d.opening_extra
             FROM daily_clock c JOIN daily_day d ON d.day=c.current_day
             CROSS JOIN metadata m CROSS JOIN new_opening_settings s",
                [],
                |r| {
                    Ok(Self {
                        dataset: r.get(0)?,
                        day: r.get(1)?,
                        openings: r.get(2)?,
                        priority: r.get(3)?,
                        commitments: r.get(4)?,
                        paused: r.get(5)?,
                    allowance: r.get(8)?,
                authoring: r.get(6)?,
                introduction_reset: r.get(7)?,
                    })
                },
            )
            .optional()?)
    }
}

pub fn status(db: &Connection, id: i64) -> Result<Option<Value>> {
    let row: Option<(String, Option<i64>, Option<i64>, String, Option<String>)> = db
        .query_row(
            "SELECT target,legacy_availability,nullif(reply_epoch,-1),state,summary
             FROM opening_priority WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((target, availability, reply_epoch, mut state, summary)) = row else {
        return Ok(None);
    };
    let mut detail = summary
        .as_deref()
        .map(serde_json::from_str::<Value>)
        .transpose()?;
    if matches!(state.as_str(), "pending" | "blocked") {
        let current = Basis::current(db)?;
        let basis = detail
            .as_ref()
            .and_then(|v| v.get("basis"))
            .cloned()
            .map(serde_json::from_value::<Basis>)
            .transpose()?;
        let projected = state == "blocked"
            || current
                .as_ref()
                .map(|basis| published_through(db, basis))
                .transpose()?
                .flatten()
                .is_some_and(|through| through >= id);
        if current != basis || !projected {
            state = "preparing".into();
            detail = None;
        }
    }
    let introduced: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM learning WHERE card_id=?1)",
        [&target],
        |r| r.get(0),
    )?;
    Ok(Some(
        json!({"goal_id":id,"target_card_id":target,"target_availability_version":availability,
        "target_reply_epoch":reply_epoch, "target_introduced":introduced,"state":state,"progress":detail}),
    ))
}

pub fn preview_status(db: &Connection, card: &str, reply_epoch: i64) -> Result<Value> {
    if let Some(goal) = active_goal(db, card, reply_epoch)? {
        return Ok(status(db, goal)?.unwrap_or(Value::Null));
    }
    let facts = db.query_row(
        "SELECT s.paused,d.opening_limit+d.opening_extra,coalesce(d.opening_charged,0)
         FROM new_opening_settings s CROSS JOIN daily_clock c
         LEFT JOIN daily_day d ON d.day=c.current_day",
        [],
        |r| {
            Ok((
                r.get::<_, bool>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        },
    )?;
    let reason = match facts {
        (true, _, _) => Some("opening_paused"),
        (_, Some(0), _) => Some("zero_daily_allowance"),
        (_, Some(limit), charged) if limit <= charged => Some("allowance_exhausted"),
        _ => None,
    };
    Ok(json!({"state":"preparing","progress":{"reason":reason}}))
}

pub fn note_introduction(db: &Connection, card: &str) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO opening_priority_introduction
         SELECT p.card_id,c.authoring,c.introduction_reset,p.schedule_version
         FROM prepared_queue p CROSS JOIN daily_clock c
         WHERE p.card_id=?1 AND EXISTS(SELECT id FROM ordinary_opening_active_goals)",
        [card],
    )?;
    Ok(())
}

#[derive(Clone)]
pub struct Goal {
    pub id: i64,
    pub target: String,
    pub current: bool,
    pub witnessed: bool,
}

#[derive(Deserialize)]
struct Witness {
    authoring: i64,
    introduction_reset: i64,
    schedule_floor: i64,
}

#[derive(Deserialize)]
struct PendingProof {
    #[serde(default)]
    completion_basis: Option<Witness>,
    #[serde(default)]
    next: Vec<WitnessCard>,
}

#[derive(Deserialize)]
struct WitnessCard {
    card_id: String,
}

struct RootWitness {
    goal: Goal,
    basis: Witness,
    cards: Vec<String>,
    checked: usize,
}

#[derive(Default)]
pub(crate) struct RootScan {
    goals: Vec<Goal>,
    witness: Option<RootWitness>,
}

impl RootScan {
    /// Retain addressed checks across read deadlines. The caller owns the
    /// coherent Queue basis and discards this scan whenever that basis changes.
    pub(crate) async fn resume(
        &mut self,
        db: &Connection,
        after: i64,
        checkpoint: &impl AsyncFn() -> bool,
    ) -> Result<Option<Vec<Goal>>> {
        let mut root = db.prepare_cached(&format!(
            "SELECT id,target,EXISTS(SELECT 1 FROM current_opening_catalog_reply
                         WHERE card=g.target AND epoch=g.reply_epoch),summary,completion_cards
             FROM opening_priority g WHERE id>?1 AND game_line IS NULL AND state IN {ACTIVE} ORDER BY id LIMIT 1"
        ))?;
        let mut introduced = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM opening_priority_introduction
             WHERE card_id=?1 AND authoring=?2 AND introduction_reset=?3 AND schedule_version>?4)",
        )?;
        while self.goals.len() < ROOTS {
            if checkpoint().await {
                return Ok(None);
            }
            if let Some(witness) = self.witness.as_mut() {
                let mut complete = true;
                while let Some(card) = witness.cards.get(witness.checked) {
                    #[cfg(test)]
                    priority_proof_fixture_step();
                    if checkpoint().await {
                        #[cfg(test)]
                        PRIORITY_TEST_EXPIRIES.with(|slot| {
                            if let Some(expiries) = slot.borrow().as_ref() {
                                expiries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            }
                        });
                        return Ok(None);
                    }
                    if !introduced.query_row(
                        (card, witness.basis.authoring, witness.basis.introduction_reset,
                            witness.basis.schedule_floor),
                        |r| r.get::<_, bool>(0),
                    )? {
                        complete = false;
                        break;
                    }
                    witness.checked += 1;
                }
                let mut witness = self.witness.take().unwrap();
                witness.goal.witnessed = complete && !witness.cards.is_empty();
                self.goals.push(witness.goal);
                continue;
            }
            let mut rows = root.query([self.goals.last().map_or(after, |goal| goal.id)])?;
            let Some(row) = rows.next()? else {
                break;
            };
            let goal = Goal {
                id: row.get(0)?,
                target: row.get(1)?,
                current: row.get(2)?,
                witnessed: false,
            };
            let summary: Option<String> = row.get(3)?;
            if let Some(summary) = summary {
                let proof: PendingProof = serde_json::from_str(&summary)?;
                if let Some(basis) = proof.completion_basis {
                    // One addressed witness is at most 512 KiB. Parse it once
                    // before retaining its cursor across read transactions.
                    let stored: Option<Vec<u8>> = row.get(4)?;
                    let cards = match stored {
                        Some(data) => serde_json::from_slice(&data)?,
                        None => proof.next.into_iter().map(|card| card.card_id).collect(),
                    };
                    self.witness = Some(RootWitness { goal, basis, cards, checked: 0 });
                    continue;
                }
            }
            self.goals.push(goal);
        }
        Ok(Some(std::mem::take(&mut self.goals)))
    }
}

#[cfg(test)]
pub fn roots(db: &Connection, after: i64) -> Result<Vec<Goal>> {
    crate::daily_plan::complete_inline(roots_resumable(db, after, &async || false))
}

#[cfg(test)]
async fn roots_resumable(
    db: &Connection,
    after: i64,
    stopped: &impl AsyncFn() -> bool,
) -> Result<Vec<Goal>> {
    RootScan::default().resume(db, after, stopped).await?
        .ok_or_else(|| crate::daily_openings::OpeningProjectionExpired.into())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Proof {
    pub card: String,
    // Only unseen parents enter the daily certificate.
    pub parents: Vec<String>,
}

impl Proof {
    pub(crate) fn decoded_bytes(&self) -> usize {
        size_of::<Self>() + self.card.len()
            + self.parents.iter().map(|parent| size_of::<String>() + parent.len()).sum::<usize>()
    }
}

const PROJECTION_MATCH: &str =
    "day=?1 AND openings=?2 AND priority=?3 AND commitments=?4 AND paused=?5 AND allowance=?6";

fn projection_params(basis: &Basis) -> impl rusqlite::Params {
    (
        &basis.day,
        basis.openings,
        basis.priority,
        basis.commitments,
        basis.paused,
        basis.allowance,
    )
}

pub fn published_prefix(db: &Connection, basis: &Basis) -> Result<Option<Vec<Proof>>> {
    crate::daily_plan::complete_inline(PrefixScan::default().resume(db, basis, &async || false))
        .map(|result| result.expect("infallible prefix checkpoint"))
}

/// A stable projection is read by addressed chunk, then decoded in bounded
/// elements. Both cursors survive expiration of an individual read snapshot.
#[derive(Default)]
pub(crate) struct PrefixScan {
    head: Option<i64>,
    ordinal: i64,
    payload: Vec<u8>,
    decode: usize,
    opened: bool,
    after_comma: bool,
    closed: bool,
    entries: Vec<Proof>,
    count_only: bool,
    #[cfg(test)]
    encoded_limit: Option<usize>,
    decoded_entries: usize,
    capture_limit: Option<usize>,
    decoded_bytes: usize,
}

/// Required preparation only needs the size of a compatible prior prefix.
/// Preserve the encoded capture bound and discard each decoded entry so legacy
/// prefixes also fit when retaining their full decoded proof would not.
pub(crate) struct PrefixCount(PrefixScan);

impl Default for PrefixCount {
    fn default() -> Self {
        Self(PrefixScan { count_only: true, ..PrefixScan::default() })
    }
}

impl PrefixCount {
    pub(crate) async fn resume(
        &mut self,
        db: &Connection,
        basis: &Basis,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<Option<usize>>> {
        let result = self.0.resume(db, basis, stopped).await?;
        Ok(result.map(|published| published.map(|_| self.0.decoded_entries)))
    }
}

impl PrefixScan {
    pub(crate) fn bounded(capture_limit: usize) -> Self {
        Self { capture_limit: Some(capture_limit), ..Self::default() }
    }

    fn within_budget(&self, payload: usize, decoded: usize) -> bool {
        self.capture_limit.is_none_or(|limit| payload.saturating_add(decoded) <= limit)
    }

    fn encoded_value<T>(&self, value: Option<T>) -> Result<T> {
        if self.capture_limit.is_some() {
            value.ok_or_else(|| crate::daily_store::Preparing.into())
        } else {
            value.ok_or_else(|| anyhow::anyhow!("Opening priority prefix exceeds its byte budget"))
        }
    }

    pub(crate) async fn resume(
        &mut self,
        db: &Connection,
        basis: &Basis,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<Option<Vec<Proof>>>> {
        let hard_limit = MAX_PREFIX_CAPTURE_BYTES;
        #[cfg(test)]
        let hard_limit = self.encoded_limit.unwrap_or(hard_limit);
        let encoded_limit = self.capture_limit.map_or(hard_limit, |limit| limit.min(hard_limit));
        if self.head.is_none() {
            let head = db.query_row(
                &format!("SELECT CASE WHEN prefix_generation=0 AND octet_length(prefix)<=?7 THEN prefix END,
                          prefix_generation FROM opening_priority_projection WHERE {PROJECTION_MATCH}"),
                (&basis.day, basis.openings, basis.priority, basis.commitments,
                    basis.paused, basis.allowance, encoded_limit),
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
            ).optional()?;
            let Some((inline, generation)) = head else {
                return Ok(Some(None));
            };
            if generation == 0 {
                self.payload = self.encoded_value(inline)?.into_bytes();
            }
            self.head = Some(generation);
            self.ordinal = -1;
        }
        if let Some(generation) = self.head.filter(|generation| *generation != 0) {
            let mut query = db.prepare_cached(
                "SELECT ordinal,CASE WHEN octet_length(payload)<=?3 THEN payload END
                 FROM daily_new_prefix
                 WHERE generation=?1 AND ordinal>?2 ORDER BY ordinal LIMIT 1",
            )?;
            loop {
                if stopped().await {
                    return Ok(None);
                }
                let remaining = encoded_limit.saturating_sub(self.payload.len());
                let chunk = query.query_row((generation, self.ordinal, remaining),
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?)),
                ).optional()?;
                let Some((ordinal, chunk)) = chunk else {
                    self.head = Some(0);
                    break;
                };
                self.payload.extend(self.encoded_value(chunk)?);
                self.ordinal = ordinal;
            }
        }
        while !stopped().await {
            let remaining = &self.payload[self.decode..];
            let whitespace = remaining.iter().take(32 * 1024)
                .take_while(|byte| matches!(**byte, b' ' | b'\t' | b'\n' | b'\r')).count();
            if whitespace != 0 {
                self.decode += whitespace;
                continue;
            }
            if self.closed {
                ensure!(remaining.is_empty(), "Invalid opening priority proof array");
                return Ok(Some(Some(std::mem::take(&mut self.entries))));
            }
            if !self.opened {
                ensure!(remaining.starts_with(b"["), "Invalid opening priority proof array");
                self.opened = true;
                self.decode += 1;
                continue;
            }
            if remaining.starts_with(b"]") {
                ensure!(!self.after_comma, "Invalid opening priority proof array");
                self.closed = true;
                self.decode += 1;
                continue;
            }
            if self.decoded_entries != 0 && !self.after_comma {
                ensure!(remaining.starts_with(b","), "Invalid opening priority proof array");
                self.after_comma = true;
                self.decode += 1;
                continue;
            }
            let mut items = serde_json::Deserializer::from_slice(&remaining[..remaining.len().min(512 * 1024)])
                .into_iter::<Proof>();
            let entry = items.next().transpose()?
                .ok_or_else(|| anyhow::anyhow!("Missing opening priority proof"))?;
            self.decode += items.byte_offset();
            if self.capture_limit.is_some() {
                self.decoded_bytes += entry.decoded_bytes();
                ensure!(self.within_budget(self.payload.len(), self.decoded_bytes), crate::daily_store::Preparing);
            }
            self.decoded_entries += 1;
            if !self.count_only {
                self.entries.push(entry);
            }
            self.after_comma = false;
        }
        Ok(None)
    }
}

pub fn published_revision(db: &Connection, basis: &Basis) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            &format!("SELECT revision FROM opening_priority_projection WHERE {PROJECTION_MATCH}"),
            projection_params(basis),
            |row| row.get(0),
        )
        .optional()?)
}

pub fn published_through(db: &Connection, basis: &Basis) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            &format!(
                "SELECT processed_through FROM opening_priority_projection WHERE {PROJECTION_MATCH}"
            ),
            projection_params(basis),
            |row| row.get(0),
        )
        .optional()?)
}

/// The previous lane's proof remains a publication frontier when a grade
/// changes commitments without changing the inputs that determine its order.
pub fn compatible_frontier(db: &Connection, basis: &Basis) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT processed_through FROM opening_priority_projection
         WHERE day=?1 AND openings=?2 AND priority=?3 AND paused=?4 AND allowance=?5",
            (
                &basis.day,
                basis.openings,
                basis.priority,
                basis.paused,
                basis.allowance,
            ),
            |row| row.get(0),
        )
        .optional()?)
}

pub fn advance_projection(db: &Connection, through: i64) -> Result<()> {
    db.execute(
        "UPDATE opening_priority_projection SET processed_through=?1 WHERE singleton=1",
        [through],
    )?;
    Ok(())
}

pub fn publish_prefix(
    db: &Connection,
    basis: &Basis,
    inline: &str,
    generation: i64,
    through: i64,
) -> Result<()> {
    db.execute(
        "INSERT INTO opening_priority_projection
        (singleton,day,openings,priority,commitments,paused,prefix,processed_through,allowance,prefix_generation)
        VALUES (1,?1,?2,?3,?4,?5,?6,?7,?8,?9)
        ON CONFLICT(singleton) DO UPDATE SET day=excluded.day,openings=excluded.openings,
          priority=excluded.priority,commitments=excluded.commitments,paused=excluded.paused,
          prefix=excluded.prefix,processed_through=excluded.processed_through,allowance=excluded.allowance,
          prefix_generation=excluded.prefix_generation,revision=revision+1",
        params![
            basis.day, basis.openings, basis.priority, basis.commitments, basis.paused, inline,
            through, basis.allowance, generation,
        ],
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    Unknown,
    Unavailable,
    Cycle,
    Limit,
}

impl Block {
    pub fn code(self) -> &'static str {
        match self {
            Self::Unknown => "unknown_prerequisites",
            Self::Unavailable => "unavailable_parent",
            Self::Cycle => "dependency_cycle",
            Self::Limit => "resolution_limit",
        }
    }
}

pub struct Graph<'a> {
    pub routes: &'a HashMap<String, Prerequisites>,
    pub availability: &'a HashMap<String, i64>,
    pub introduced: &'a HashSet<String>,
}

struct Frame {
    card: String,
    routes: BinaryHeap<Reverse<(usize, usize)>>,
    prepared_routes: usize,
    current_route: Option<usize>,
    next_parent: usize,
    checkpoint: usize,
    reason: Block,
}

impl Frame {
    fn current<'a>(&self, graph: &Graph<'a>) -> &'a [String] {
        match &graph.routes[&self.card] {
            Prerequisites::Routes(routes) => &routes[self.current_route.expect("selected route")],
            Prerequisites::NoneRequired => &[],
            Prerequisites::Unknown => unreachable!("unknown routes never enter the resolver"),
        }
    }
}

pub enum Resolution {
    More,
    Complete(Vec<Proof>),
    Blocked(Block),
}

/// Carries an unfinished DFS across bounded planning turns. A failed branch
/// discards only additions after that branch's checkpoint.
#[derive(Default)]
pub struct Resolver {
    stack: Vec<Frame>,
    on_stack: HashSet<String>,
    examined: HashSet<String>,
    resolved: HashSet<String>,
    order: Vec<Proof>,
    trials: usize,
}

impl Resolver {
    fn enter(&mut self, card: &str, graph: &Graph<'_>) -> Result<(), Block> {
        if self.on_stack.contains(card) {
            return Err(Block::Cycle);
        }
        if self.examined.insert(card.to_owned()) && self.examined.len() > MAX_CARDS {
            return Err(Block::Limit);
        }
        if !graph.availability.contains_key(card) {
            return Err(Block::Unavailable);
        }
        match graph.routes.get(card) {
            Some(Prerequisites::NoneRequired) => {}
            Some(Prerequisites::Routes(routes)) if !routes.is_empty() => {}
            _ => return Err(Block::Unknown),
        }
        self.on_stack.insert(card.to_owned());
        self.stack.push(Frame {
            card: card.to_owned(),
            routes: BinaryHeap::new(),
            prepared_routes: 0,
            current_route: None,
            next_parent: 0,
            checkpoint: self.order.len(),
            reason: Block::Unknown,
        });
        Ok(())
    }

    fn abandon(&mut self, reason: Block) {
        let frame = self.stack.last_mut().unwrap();
        frame.reason = match (frame.reason, reason) {
            (Block::Cycle, _) | (_, Block::Cycle) => Block::Cycle,
            (Block::Unavailable, _) | (_, Block::Unavailable) => Block::Unavailable,
            _ => reason,
        };
        for entry in self.order.drain(frame.checkpoint..) {
            self.resolved.remove(&entry.card);
        }
        frame.current_route = None;
        frame.next_parent = 0;
    }

    pub fn resume(
        &mut self,
        root: &str,
        graph: &Graph<'_>,
        stopped: impl Fn() -> bool,
    ) -> Resolution {
        if self.stack.is_empty()
            && let Err(reason) = self.enter(root, graph)
        {
            return Resolution::Blocked(reason);
        }
        loop {
            if stopped() {
                return Resolution::More;
            }
            let frame = self.stack.last_mut().unwrap();
            let routes = &graph.routes[&frame.card];
            // Count and enqueue one alternative per iteration so a large
            // authored frontier is itself resumable across time slices.
            if let Prerequisites::Routes(routes) = routes
                && let Some(route) = routes.get(frame.prepared_routes)
            {
                let unseen = route
                    .iter()
                    .filter(|id| !graph.introduced.contains(*id))
                    .count();
                // The compiler emits alternative vectors in canonical order.
                frame.routes.push(Reverse((unseen, frame.prepared_routes)));
                frame.prepared_routes += 1;
                continue;
            }
            if frame.current_route.is_none() {
                let route = match routes {
                    Prerequisites::NoneRequired => Some(0),
                    _ => frame.routes.pop().map(|Reverse((_, index))| index),
                };
                let Some(route) = route else {
                    let frame = self.stack.pop().unwrap();
                    self.on_stack.remove(&frame.card);
                    if self.stack.is_empty() {
                        return Resolution::Blocked(frame.reason);
                    }
                    self.abandon(frame.reason);
                    continue;
                };
                self.trials += 1;
                if self.trials > MAX_ALTERNATIVES {
                    return Resolution::Blocked(Block::Limit);
                }
                frame.current_route = Some(route);
                frame.next_parent = 0;
                frame.checkpoint = self.order.len();
            }
            let idx = frame.next_parent;
            if let Some(parent) = frame.current(graph).get(idx).cloned() {
                frame.next_parent += 1;
                if graph.introduced.contains(&parent) {
                    if self.examined.insert(parent.clone()) && self.examined.len() > MAX_CARDS {
                        return Resolution::Blocked(Block::Limit);
                    }
                    if !graph.availability.contains_key(&parent) {
                        self.abandon(Block::Unavailable);
                    }
                } else if !self.resolved.contains(&parent) {
                    match self.enter(&parent, graph) {
                        Ok(()) => {}
                        Err(Block::Limit) => return Resolution::Blocked(Block::Limit),
                        Err(reason) => self.abandon(reason),
                    }
                }
                continue;
            }
            let frame = self.stack.pop().unwrap();
            self.on_stack.remove(&frame.card);
            if !graph.introduced.contains(&frame.card) {
                let parents = frame
                    .current(graph)
                    .iter()
                    .filter(|id| !graph.introduced.contains(*id))
                    .cloned()
                    .collect();
                self.resolved.insert(frame.card.clone());
                self.order.push(Proof {
                    card: frame.card,
                    parents,
                });
            }
            if self.stack.is_empty() {
                return Resolution::Complete(std::mem::take(&mut self.order));
            }
        }
    }
}

#[derive(Clone)]
pub struct Update {
    pub id: i64,
    pub state: &'static str,
    pub summary: Value,
    pub completion_cards: Option<Vec<u8>>,
}

pub fn publish_updates(db: &Connection, basis: &Basis, entries: &[Update]) -> Result<bool> {
    if Basis::current(db)?.as_ref() != Some(basis) {
        return Ok(false);
    }
    let mut q = db.prepare_cached(&format!(
        "UPDATE opening_priority SET state=?2,summary=?3,completion_cards=?4 WHERE id=?1 AND state IN {ACTIVE}"
    ))?;
    for entry in entries {
        let mut summary = entry.summary.clone();
        summary["basis"] = serde_json::to_value(basis)?;
        let text = serde_json::to_string(&summary)?;
        ensure!(
            text.len() <= 15 * 1024,
            "opening priority status exceeds its bound"
        );
        q.execute(params![entry.id, entry.state, text, entry.completion_cards])?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daily_store::Preparing;

    #[tokio::test]
    async fn bounded_priority_prefix_signals_combined_capture_budget() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::Database::init(&files.path().join("bounded-prefix.sqlite3"))?;
        crate::daily_store::prepare_required_test_day(&mut db, chrono::Utc::now().timestamp())?;
        let basis = Basis::current(&db)?.expect("prepared day");
        db.execute(
            "INSERT INTO daily_new_stage(generation,day,kind) VALUES(1,?1,'opening')",
            [&basis.day],
        )?;
        let expected = vec![Proof {
            card: "reply".into(),
            parents: vec!["parent".into()],
        }];
        let encoded = serde_json::to_vec(&expected)?;
        for (ordinal, chunk) in encoded.chunks(7).enumerate() {
            db.execute("INSERT INTO daily_new_prefix VALUES(1,?1,?2)", (ordinal, chunk))?;
        }
        publish_prefix(&db, &basis, "[]", 1, 1)?;

        // At this allowance the payload fits, but retaining the decoded proof
        // along with the payload exceeds the caller's remaining capture budget.
        let error = PrefixScan::bounded(encoded.len())
            .resume(&db, &basis, &async || false).await.unwrap_err();
        assert!(error.is::<Preparing>());
        let mut count = PrefixCount::default();
        assert_eq!(count.resume(&db, &basis, &async || false).await?, Some(Some(1)));
        assert!(count.0.entries.is_empty());

        let truncated = || PrefixCount(PrefixScan {
            count_only: true,
            encoded_limit: Some(encoded.len() - 1),
            ..PrefixScan::default()
        });
        let mut staged = truncated();
        assert!(staged.resume(&db, &basis, &async || false).await.is_err());
        assert!(staged.0.payload.len() < encoded.len());
        let inline = std::str::from_utf8(&encoded)?;
        publish_prefix(&db, &basis, inline, 0, 1)?;
        let mut inline_scan = truncated();
        assert!(inline_scan.resume(&db, &basis, &async || false).await.is_err());
        assert!(inline_scan.0.payload.is_empty());
        // A staged head addresses chunks and never reads its unused inline value.
        let filler = format!("[{}]", " ".repeat(encoded.len() * 2));
        publish_prefix(&db, &basis, &filler, 1, 1)?;
        let mut staged = PrefixCount(PrefixScan {
            count_only: true,
            encoded_limit: Some(encoded.len()),
            ..PrefixScan::default()
        });
        assert_eq!(staged.resume(&db, &basis, &async || false).await?, Some(Some(1)));
        let prefix = PrefixScan::bounded(1024).resume(&db, &basis, &async || false).await?;
        assert_eq!(prefix, Some(Some(expected)));

        // Resume from a full buffer. This chunk exceeds both limits, so the
        // bounded caller must receive Preparing rather than the legacy error.
        let max = 32 * 1024 * 1024;
        let mut full = PrefixScan {
            head: Some(1),
            ordinal: -1,
            payload: vec![0; max],
            ..PrefixScan::bounded(max)
        };
        let error = full.resume(&db, &basis, &async || false).await.unwrap_err();
        assert!(error.is::<Preparing>());
        full.capture_limit = None;
        let error = full.resume(&db, &basis, &async || false).await.unwrap_err();
        assert_eq!(error.to_string(), "Opening priority prefix exceeds its byte budget");
        Ok(())
    }
}
