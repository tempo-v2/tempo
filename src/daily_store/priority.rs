use super::{
    AuthoredRows, BATCH, CAPTURE_BYTES, Clock, Day, Draft, Openings, PrerequisiteCapture,
    Preparation, Preparing, Quantum, charged, focus, insert_slots,
    order_focus_cards, publish_slots, saved_rank_day, saved_rank_page, stage_allocation,
};
use crate::daily_openings::OpeningProjectionExpired;
use crate::opening_priority::{
    self as goals, Basis, Goal, Graph, PrefixCount, Proof, Resolution, Resolver, RootScan, Update,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior::Immediate};
use serde_json::json;
use std::{
    collections::{HashSet, VecDeque},
    future::{Future, poll_fn},
    pin::Pin,
    rc::Rc,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

// Count the serialized array and the decoded proof together. Reserving half
// the capture budget covers spare vector capacity and per-entry scratch space
// while the worker retains a window (one goal's witness is separately bounded).
pub(super) const PREFIX_WINDOW_BYTES: usize = CAPTURE_BYTES / 2;

#[cfg(test)]
thread_local! {
    static PREFIX_WINDOW_FIXTURE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Disposable state under one coherent generation fence. The persisted prefix
/// lets optional rank publication reuse the selected dependencies.
pub(super) struct Pass {
    basis: Basis,
    input: Rc<Openings>,
    pinned: HashSet<String>,
    cursor: i64,
    roots: VecDeque<Goal>,
    resolver: Resolver,
    root_scan: RootScan,
    observation: Option<Observation>,
    prefix: Rc<Vec<Proof>>,
    prefix_bytes: usize,
    prefix_full: bool,
    allocated: HashSet<String>,
    done: bool,
    published: Option<usize>,
    published_through: i64,
    pending_updates: Vec<Update>,
    fresh_order: bool,
    schedule_floor: i64,
    base_order: Option<Vec<String>>,
    update_cursor: usize,
    publication: Option<Publication>,
    exhausted: bool,
}

impl Pass {
    fn new(
        basis: Basis,
        input: Openings,
        fresh_order: bool,
        schedule_floor: i64,
        published: Option<usize>,
        published_through: i64,
    ) -> Self {
        let pinned = input.pinned.clone();
        Self {
            basis,
            input: Rc::new(input),
            allocated: pinned.clone(),
            pinned,
            cursor: 0,
            roots: VecDeque::new(),
            resolver: Resolver::default(),
            root_scan: RootScan::default(),
            observation: None,
            prefix: Rc::default(),
            prefix_bytes: 2,
            prefix_full: false,
            done: false,
            published,
            published_through,
            pending_updates: Vec::new(),
            fresh_order,
            schedule_floor,
            base_order: None,
            update_cursor: 0,
            publication: None,
            exhausted: false,
        }
    }

    async fn advance(
        &mut self,
        stopped: impl Fn() -> bool,
        quantum: &Quantum,
        zero_allowance: bool,
    ) -> Result<Vec<Update>> {
        let mut updates = Vec::new();
        while let Some(goal) = self.roots.front().cloned() {
            quantum.checkpoint().await;
            if stopped() {
                break;
            }
            let update = if self.observation.is_some() {
                let Some(update) = self.observe(&goal, &stopped, quantum).await? else {
                    break;
                };
                update
            } else if goal.witnessed {
                Update {
                    id: goal.id,
                    state: "fulfilled",
                    summary: json!({"remaining":0,"next":[]}),
                    completion_cards: None,
                }
            } else if !goal.current {
                Update {
                    id: goal.id,
                    state: "invalidated",
                    summary: json!({"reason":"target_lifecycle_changed"}),
                    completion_cards: None,
                }
            } else {
                let graph = Graph {
                    routes: &self
                        .input
                        .authored
                        .as_ref()
                        .expect("ordinary opening projection")
                        .projection
                        .prerequisites,
                    availability: &self.input.lifecycles,
                    introduced: &self.input.introduced,
                };
                match self.resolver.resume(&goal.target, &graph, || stopped() || quantum.expired()) {
                    Resolution::More if !stopped() => continue,
                    Resolution::More => break,
                    Resolution::Blocked(reason) => Update {
                        id: goal.id,
                        state: "blocked",
                        summary: json!({"reason":reason.code()}),
                        completion_cards: None,
                    },
                    Resolution::Complete(proof) => {
                        if proof.is_empty() {
                            Update {
                                id: goal.id,
                                state: "fulfilled",
                                summary: json!({"remaining":0,"next":[]}),
                                completion_cards: None,
                            }
                        } else {
                            self.observation = Some(Observation::new(self, &goal.target, proof, zero_allowance));
                            continue;
                        }
                    }
                }
            };
            self.cursor = update.id;
            updates.push(update);
            self.resolver = Resolver::default();
            self.roots.pop_front();
        }
        Ok(updates)
    }

    async fn observe(
        &mut self,
        goal: &Goal,
        stopped: impl Fn() -> bool,
        quantum: &Quantum,
    ) -> Result<Option<Update>> {
        let observation = self.observation.as_mut().unwrap();
        while !observation.entries.is_empty() {
            quantum.checkpoint().await;
            if stopped() {
                return Ok(None);
            }
            let entry = observation.entries.pop_front().unwrap();
            if observation.remaining != observation.entries.len() + 1 {
                observation.hash.update(b",");
            }
            let bytes_before = observation.hash.count();
            serde_json::to_writer(&mut observation.hash, &entry)?;
            if let Some(cards) = observation.completion_cards.as_mut() {
                if cards.len() > 1 {
                    cards.push(b',');
                }
                serde_json::to_writer(&mut *cards, &entry.card)?;
                ensure!(cards.len() < 512 * 1024, "Opening priority witness exceeds its byte budget");
            }
            if !self.prefix_full && self.prefix.len() + observation.selected.len() < self.input.limit
                && !self.allocated.contains(&entry.card)
                && !observation.allocated.contains(&entry.card)
                && self.input.priority_available.contains_key(&entry.card)
                && entry.parents.iter().all(|parent| {
                    self.allocated.contains(parent) || observation.allocated.contains(parent)
                })
            {
                let encoded_bytes = usize::try_from(observation.hash.count() - bytes_before)?;
                let bytes = self.prefix_bytes + encoded_bytes + entry.decoded_bytes() + 1;
                let budget = PREFIX_WINDOW_BYTES;
                #[cfg(test)]
                let budget = PREFIX_WINDOW_FIXTURE.with(|limit| limit.get().unwrap_or(budget));
                if bytes <= budget {
                    self.prefix_bytes = bytes;
                    observation.allocated.insert(entry.card.clone());
                    observation.selected.push(entry);
                } else {
                    // Keep the overlay in goal order. This pass can still
                    // update the durable goal witnesses. Accepted work changes
                    // the basis and leaves less of the proof to prepare.
                    self.prefix_full = true;
                }
            }
        }
        let mut observation = self.observation.take().unwrap();
        observation.hash.update(b"]");
        if let Some(cards) = observation.completion_cards.as_mut() {
            cards.push(b']');
        }
        self.allocated.extend(observation.allocated);
        Rc::get_mut(&mut self.prefix).unwrap().append(&mut observation.selected);
        Ok(Some(Update {
            id: goal.id,
            state: "pending",
            summary: json!({
                "remaining":observation.remaining,"next":observation.next,
                "prefix":observation.completion_cards.is_some(),
                "proof_fingerprint":observation.hash.finalize().to_hex().to_string(),
                "reason":observation.reason,
                "completion_basis": {"authoring":self.basis.authoring,
                    "introduction_reset":self.basis.introduction_reset,
                    "schedule_floor":self.schedule_floor},
            }),
            completion_cards: observation.completion_cards,
        }))
    }
}

struct Observation {
    entries: VecDeque<Proof>,
    remaining: usize,
    hash: blake3::Hasher,
    completion_cards: Option<Vec<u8>>,
    next: Vec<serde_json::Value>,
    reason: &'static str,
    allocated: HashSet<String>,
    selected: Vec<Proof>,
}

impl Observation {
    fn new(pass: &Pass, target: &str, proof: Vec<Proof>, zero_allowance: bool) -> Self {
        let first = &proof[0].card;
        let reason = if pass.basis.paused {
            "opening_paused"
        } else if zero_allowance {
            "zero_daily_allowance"
        } else if pass.input.limit == 0 {
            "allowance_exhausted"
        } else if pass.input.schedule_held.contains(first) {
            "waiting_next_day_schedule_cutoff"
        } else if pass.pinned.contains(first) {
            "already_active_or_committed"
        } else if first != target {
            "awaiting_parents"
        } else {
            "awaiting_study"
        };
        let next = proof.iter().take(20).map(|entry| json!({
            "card_id":entry.card,"role":if entry.card == target { "target" } else { "parent" }
        })).collect();
        let mut hash = blake3::Hasher::new();
        hash.update(b"[");
        Self {
            remaining: proof.len(),
            completion_cards: (proof.len() > 20).then(|| vec![b'[']),
            entries: proof.into(),
            hash,
            next,
            reason,
            allocated: HashSet::new(),
            selected: Vec::new(),
        }
    }
}

/// A progress refresh can change the witness without changing any slot in
/// the current lane. Preserve that lane if its exact ordered dependencies agree.
const COMPARE_SLOT_SQL: &str = "SELECT ordinal,card_id,availability_version,parents FROM daily_new
 WHERE day=?1 AND generation=?2 AND generation>0 AND kind='opening' AND committed=0
   AND (ordinal,card_id)>(?3,?4) ORDER BY ordinal,card_id LIMIT 1";

struct SlotComparison {
    ordinal: i64,
    card: String,
    selected: usize,
    unchanged: Option<bool>,
}

impl Default for SlotComparison {
    fn default() -> Self {
        Self { ordinal: i64::MIN, card: String::new(), selected: 0, unchanged: None }
    }
}

impl SlotComparison {
    async fn resume(
        &mut self,
        db: &Connection,
        day: &Day,
        clock: &Clock,
        draft: &Draft,
        introduced: &HashSet<String>,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<bool>> {
        if day.opening_head == 0 || !day.openings_ready(clock) || draft.source != day.source {
            return Ok(Some(false));
        }
        let mut query = db.prepare_cached(COMPARE_SLOT_SQL)?;
        while !stopped().await {
            let row = query.query_row((&day.key, day.opening_head, self.ordinal, &self.card), |row|
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?, row.get::<_, String>(3)?))
            ).optional()?;
            match (row, draft.selected.get(self.selected)) {
                (None, None) => return Ok(Some(true)),
                (Some((ordinal, card, version, parents)), Some((selected, availability)))
                    if card == selected.card && version == *availability =>
                {
                    let parents = serde_json::from_str::<Vec<String>>(&parents)?;
                    let pending: HashSet<_> = parents.iter()
                        .filter(|parent| !introduced.contains(*parent)).collect();
                    if pending.len() != selected.waiting_on.len()
                        || selected.waiting_on.iter().any(|parent| !pending.contains(parent))
                    {
                        return Ok(Some(false));
                    }
                    self.ordinal = ordinal;
                    self.card = card;
                    self.selected += 1;
                }
                _ => return Ok(Some(false)),
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static STAGE_EXPIRY_FIXTURE: std::cell::RefCell<Option<Arc<std::sync::atomic::AtomicUsize>>> =
        const { std::cell::RefCell::new(None) };
    pub(super) static FINAL_WRITER_FIXTURE: std::cell::RefCell<Option<Arc<std::sync::atomic::AtomicUsize>>> =
        const { std::cell::RefCell::new(None) };
    pub(super) static INPUT_EXPIRY_FIXTURE: std::cell::RefCell<Option<Arc<InputExpiryFixture>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct InputExpiryFixture {
    pub expiries: std::sync::atomic::AtomicUsize,
    pub compile_expiries: std::sync::atomic::AtomicUsize,
    pub discard_addition_progress: bool,
    pub addition_expiries: std::sync::atomic::AtomicUsize,
    pub addition_stage_expiries: std::sync::atomic::AtomicUsize,
    pub ordinary_publication: Option<OrdinaryPublicationGate>,
    pub addition_publication: Option<OrdinaryPublicationGate>,
    pub held_exact_scope: Option<String>,
    pub exact_expiries: std::sync::Mutex<Vec<(String, usize)>>,
}

#[cfg(test)]
pub(super) struct OrdinaryPublicationGate {
    pub version: i64,
    pub waiting: std::sync::atomic::AtomicBool,
    pub release: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
async fn hold_publication(version: i64, preparation: Preparation<'_>, addition: bool) {
    use std::sync::atomic::Ordering::SeqCst;

    let fixture = INPUT_EXPIRY_FIXTURE.with(|slot| slot.borrow().clone());
    let Some(gate) = fixture.as_ref().and_then(|fixture| {
        if addition { fixture.addition_publication.as_ref() } else { fixture.ordinary_publication.as_ref() }
    }) else {
        return;
    };
    if addition || gate.version == version {
        gate.waiting.store(true, SeqCst);
        poll_fn(|_| {
            if gate.release.load(SeqCst) || preparation.shutdown().is_some_and(|stop| *stop.borrow()) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }).await;
    }
}

#[cfg(test)]
pub(super) fn discards_addition_progress() -> bool {
    INPUT_EXPIRY_FIXTURE.with(|slot| {
        slot.borrow().as_ref().is_some_and(|fixture| fixture.discard_addition_progress)
    })
}

#[cfg(test)]
pub(super) fn exact_focus_fixture_held(line: &str) -> bool {
    INPUT_EXPIRY_FIXTURE.with(|slot| slot.borrow().as_ref().is_some_and(|fixture| {
        fixture.held_exact_scope.as_deref() == Some(line)
            && fixture.exact_expiries.lock().unwrap().iter()
                .filter(|(current, _)| current == line).count() >= 2
    }))
}

#[cfg(test)]
pub(super) fn record_exact_focus_expiry(line: &str, ply: usize) {
    INPUT_EXPIRY_FIXTURE.with(|slot| {
        if let Some(fixture) = slot.borrow().as_ref() {
            fixture.exact_expiries.lock().unwrap().push((line.to_owned(), ply));
        }
    });
}

#[cfg(test)]
pub(super) fn expires_input_fixture(work: &std::cell::Cell<usize>) -> bool {
    INPUT_EXPIRY_FIXTURE.with(|slot| {
        let fixture = slot.borrow();
        let Some(fixture) = fixture.as_ref() else { return false; };
        let previous = work.get();
        work.set(previous + 1);
        if previous == 12 {
            fixture.expiries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        previous >= 12
    })
}

#[cfg(test)]
pub(super) fn holds_unrelated_writer_submissions() -> bool {
    FINAL_WRITER_FIXTURE.with(|slot| slot.borrow().as_ref().is_some_and(|fixture| {
        // A submission sweeps cancelled claims. Isolate the held interval
        // so this test exercises a retry before that normal mailbox sweep.
        (1..=3).contains(&fixture.load(std::sync::atomic::Ordering::SeqCst))
    }))
}

type DraftWork = Pin<Box<dyn Future<Output = (Vec<String>, Draft)>>>;

struct Publication {
    build: Option<DraftWork>,
    draft: Option<Arc<Draft>>,
    comparison: SlotComparison,
    generation: Option<i64>,
    slot: usize,
    dependency_slot: usize,
    dependency_index: usize,
    proof_index: usize,
    payload: Vec<u8>,
    encoded: bool,
    prefix_offset: usize,
    opening_head: i64,
}

impl Publication {
    fn new(
        input: Rc<Openings>,
        prefix: Rc<Vec<Proof>>,
        order: Option<Vec<String>>,
        day: &Day,
        clock: &Clock,
    ) -> Self {
        let version = clock.openings;
        let source = input.source(day);
        let build = Box::pin(async move {
            // Return control to the worker after a bounded batch without
            // dropping the draft's selector/candidate cursors.
            let steps = std::cell::Cell::new(0);
            let checkpoint = async || {
                cooperate(&steps, cpu_batch()).await;
                false
            };
            let order = match order {
                Some(order) => order,
                None => input.saved_order_resumable(&checkpoint).await.unwrap(),
            };
            let draft = input.draft_resumable(version, &order, source, &prefix, &checkpoint).await.unwrap();
            (order, draft)
        });
        Self {
            build: Some(build), draft: None, comparison: SlotComparison::default(),
            generation: None, slot: 0, dependency_slot: 0, dependency_index: 0,
            proof_index: 0, payload: vec![b'['], encoded: false, prefix_offset: 0,
            opening_head: day.opening_head,
        }
    }
    async fn stage(
        &mut self,
        preparation: Preparation<'_>,
        day: &Day,
        basis: &StageBasis,
        proof: &[Proof],
        deadline: Instant,
        quantum: &Quantum,
    ) -> Result<bool> {
        let stopped = || preparation.stopped(deadline);
        #[cfg(test)]
        let stage_steps = std::cell::Cell::new(0);
        let checkpoint = async || {
            quantum.checkpoint().await;
            #[cfg(test)]
            if matches!(basis, StageBasis::Addition(_))
                && INPUT_EXPIRY_FIXTURE.with(|slot| {
                    let fixture = slot.borrow();
                    let Some(fixture) = fixture.as_ref() else { return false; };
                    let step = stage_steps.get();
                    stage_steps.set(step + 1);
                    if step == 3 {
                        fixture.addition_stage_expiries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    step >= 3
                })
            {
                return true;
            }
            stopped()
        };
        while self.proof_index < proof.len() {
            if checkpoint().await {
                return Ok(false);
            }
            let encoded = serde_json::to_vec(&proof[self.proof_index])?;
            ensure!(self.payload.len() + encoded.len() + 1 < super::CAPTURE_BYTES,
                "Opening priority prefix exceeds its byte budget");
            if self.proof_index != 0 {
                self.payload.push(b',');
            }
            self.payload.extend(encoded);
            self.proof_index += 1;
        }
        if !self.encoded {
            self.payload.push(b']');
            self.encoded = true;
        }
        let use_slots = !self.comparison.unchanged.unwrap()
            && (matches!(basis, StageBasis::Addition(_)) || day.opening_limit > super::INLINE_NEW_SLOTS
                || day.opening_head != 0);
        let chunk_bytes = 32 * 1024;
        #[cfg(test)]
        let chunk_bytes = STAGE_EXPIRY_FIXTURE.with(|slot| {
            let addition = matches!(basis, StageBasis::Addition(_))
                && INPUT_EXPIRY_FIXTURE.with(|slot| slot.borrow().is_some());
            if slot.borrow().is_some() || addition { 64 } else { chunk_bytes }
        });
        let use_prefix = self.payload.len() > chunk_bytes;
        if !use_slots && !use_prefix {
            return Ok(true);
        }
        if checkpoint().await {
            return Ok(false);
        }
        let generation = match self.generation {
            Some(value) => value,
            None => {
                let mut allocate = stage_allocation(day.key.clone(), "opening");
                let basis = basis.clone();
                let head = day.opening_head;
                let fresh = day.fresh;
                let generation = preparation.write_resumable(deadline, move |db| {
                    ensure!(basis.current(db, head, fresh)?, PublicationStale);
                    allocate(db)
                }).await?;
                if use_slots {
                    // Attach the inactive generation before a final writer
                    // proposal can share this draft, even if it later expires.
                    Arc::get_mut(self.draft.as_mut().unwrap())
                        .context("Opening draft was shared before staging")?
                        .staged = Some(generation);
                }
                self.generation = Some(generation);
                generation
            }
        };
        if use_slots {
            let draft = self.draft.as_ref().unwrap().clone();
            while self.slot < draft.selected.len() {
                if checkpoint().await {
                    return Ok(false);
                }
                let offset = self.slot;
                let end = (offset + BATCH - 1).min(draft.selected.len());
                let batch = draft.selected[offset..end].to_vec();
                let key = day.key.clone();
                self.stage_write(preparation, day, basis, deadline, move |db| {
                    insert_slots(db, &key, "opening", generation, offset, &batch)
                }).await?;
                self.slot = end;
            }
            while self.dependency_slot < draft.selected.len() {
                if checkpoint().await {
                    return Ok(false);
                }
                let mut child = self.dependency_slot;
                let mut edge = self.dependency_index;
                let mut batch = Vec::new();
                for _ in 0..BATCH {
                    let Some((slot, _)) = draft.selected.get(child) else { break; };
                    if let Some(parent) = slot.waiting_on.get(edge) {
                        batch.push((parent.clone(), slot.card.clone()));
                        edge += 1;
                    } else {
                        child += 1;
                        edge = 0;
                    }
                }
                if !batch.is_empty() {
                    self.stage_write(preparation, day, basis, deadline, move |db| {
                        let mut insert = db.prepare_cached("INSERT INTO daily_new_parent VALUES(?1,?2,?3)")?;
                        for (parent, child) in &batch {
                            insert.execute((generation, parent, child))?;
                        }
                        Ok(())
                    }).await?;
                }
                self.dependency_slot = child;
                self.dependency_index = edge;
            }
        }
        while use_prefix && self.prefix_offset < self.payload.len() {
            #[cfg(test)]
            if STAGE_EXPIRY_FIXTURE.with(|slot| slot.borrow().is_some()) {
                std::thread::sleep(Duration::from_millis(125));
            }
            if checkpoint().await {
                #[cfg(test)]
                STAGE_EXPIRY_FIXTURE.with(|slot| {
                    if let Some(expiries) = slot.borrow().as_ref() {
                        expiries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                });
                return Ok(false);
            }
            let offset = self.prefix_offset;
            let end = (offset + chunk_bytes).min(self.payload.len());
            let chunk = self.payload[offset..end].to_vec();
            self.stage_write(preparation, day, basis, deadline, move |db| {
                db.execute("INSERT INTO daily_new_prefix VALUES(?1,?2,?3)",
                    (generation, offset / chunk_bytes, &chunk))?;
                Ok(())
            }).await?;
            self.prefix_offset = end;
        }
        Ok(true)
    }

    async fn stage_write(
        &self,
        preparation: Preparation<'_>,
        day: &Day,
        basis: &StageBasis,
        deadline: Instant,
        mut write: impl FnMut(&Connection) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let basis = basis.clone();
        let head = day.opening_head;
        let fresh = day.fresh;
        let generation = self.generation.unwrap();
        preparation.write_resumable(deadline, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            ensure!(basis.current(&tx, head, fresh)?, PublicationStale);
            let now = chrono::Utc::now().timestamp();
            let before = tx.total_changes();
            ensure!(tx.execute("UPDATE daily_new_stage SET expires=?3
                WHERE generation=?1 AND expires>?2", (generation, now, now + 120))? == 1, PublicationStale);
            write(&tx)?;
            ensure!(tx.total_changes() - before <= 128, "Priority opening stage exceeds write bound");
            tx.commit()?;
            Ok(())
        }).await
    }
}

#[derive(Debug)]
struct PublicationStale;

impl std::fmt::Display for PublicationStale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opening priority publication basis or staging generation expired")
    }
}

impl std::error::Error for PublicationStale {}

fn publication_current(db: &Connection, basis: &Basis, head: i64, fresh: bool) -> Result<bool> {
    Ok(super::day_at(chrono::Utc::now().timestamp())? == basis.day
        && Basis::current(db)?.as_ref() == Some(basis)
        && super::day(db, &basis.day)?.is_some_and(|day| day.opening_head == head && day.fresh == fresh))
}


#[derive(Clone, Eq, PartialEq)]
struct OrdinaryBasis {
    dataset: String,
    day: String,
    openings: i64,
    authoring: i64,
    priority: i64,
    commitments: i64,
    allowance: usize,
    paused: bool,
    prior_rank: Option<String>,
    scope: Option<focus::Scope>,
}

impl OrdinaryBasis {
    fn capture(db: &Connection, day: &Day, clock: &Clock, scope: Option<focus::Scope>) -> Result<Self> {
        Ok(Self {
            dataset: crate::db::dataset(db)?,
            day: day.key.clone(),
            openings: clock.openings,
            authoring: clock.authoring,
            priority: clock.priority,
            commitments: day.commitments,
            allowance: day.opening_limit,
            paused: day.opening_paused,
            prior_rank: clock.last_order.clone(),
            scope,
        })
    }
}

#[derive(Clone)]
enum StageBasis {
    Priority(Basis),
    Ordinary(OrdinaryBasis),
    Addition(Box<AdditionBasis>),
}

impl StageBasis {
    fn current(&self, db: &Connection, head: i64, fresh: bool) -> Result<bool> {
        match self {
            Self::Priority(basis) => publication_current(db, basis, head, fresh),
            Self::Addition(basis) => basis.current(db),
            Self::Ordinary(basis) => {
                if super::day_at(chrono::Utc::now().timestamp())? != basis.day {
                    return Ok(false);
                }
                let clock = super::clock(db)?;
                let Some(day) = super::day(db, &basis.day)? else { return Ok(false); };
                Ok(clock.current_day.as_deref() == Some(&basis.day)
                    && day.opening_head == head && day.fresh == fresh
                    && &OrdinaryBasis::capture(db, &day, &clock, focus::scope(db, &basis.day)?)? == basis)
            }
        }
    }
}

pub(super) enum Work {
    Capturing(Box<InitialInput>),
    Preparing(Box<Pass>),
    Ordinary(Box<OrdinaryPublication>),
}

type CompileWork = Pin<Box<dyn Future<Output = Result<Openings>>>>;

pub(super) struct InitialInput {
    basis: Option<Basis>,
    fresh: bool,
    head: i64,
    prior_rank: Option<String>,
    schedule_floor: i64,
    through: i64,
    prefix_scan: Option<PrefixCount>,
    published: Option<usize>,
    authored: Option<PrerequisiteCapture>,
    scope: Option<focus::Scope>,
    focus_cards: Option<focus::CardsCapture>,
    priority: bool,
    rows: Option<Openings<AuthoredRows>>,
    member: usize,
    bytes: usize,
    rank_after: String,
    score_cursor: usize,
    score_bytes: Option<usize>,
    rank_bytes: usize,
    compile: Option<CompileWork>,
    combined_budget: bool,
}

impl InitialInput {
    fn new(
        db: &Connection,
        basis: Option<Basis>,
        day: &Day,
        clock: &Clock,
        scope: Option<focus::Scope>,
    ) -> Result<Self> {
        let priority = basis.is_some();
        let through = match &basis {
            Some(basis) => goals::compatible_frontier(db, basis)?.unwrap_or_default(),
            None => 0,
        };
        let exact = scope.as_ref().is_some_and(|scope| scope.line.is_some());
        let prior_rank = if exact { None } else { saved_rank_day(db, day, clock)?.map(str::to_owned) };
        let authored = if exact { None } else { Some(PrerequisiteCapture::new(db, day, clock, scope.as_ref())?) };
        let focus_cards = scope.as_ref().map(|scope| scope.capture_cards(db)).transpose()?;
        Ok(Self {
            basis,
            fresh: day.fresh,
            head: day.opening_head,
            prior_rank,
            schedule_floor: clock.sequence,
            through,
            prefix_scan: priority.then(PrefixCount::default),
            published: None,
            authored,
            scope,
            focus_cards,
            priority,
            rows: Some(Openings::new_capture(clock)),
            member: 0,
            bytes: 0,
            rank_after: String::new(),
            score_cursor: 0,
            score_bytes: None,
            rank_bytes: 0,
            compile: None,
            combined_budget: false,
        })
    }

    async fn resume(
        &mut self,
        db: &Connection,
        day: &Day,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<Openings>> {
        if !self.capture(db, day, stopped).await? {
            return Ok(None);
        }
        self.compile(stopped).await
    }

    async fn capture(
        &mut self,
        db: &Connection,
        day: &Day,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<bool> {
        // Only the size of the previous prefix survives this phase. Do not
        // hold its captured payload alongside the authored input capture.
        if let Some(scan) = self.prefix_scan.as_mut() {
            let basis = self.basis.as_ref().expect("priority prefix capture basis");
            let Some(published) = scan.resume(db, basis, stopped).await? else {
                return Ok(false);
            };
            self.published = published;
            self.prefix_scan = None;
        }
        if let Some(input) = self.rows.as_mut() {
            if let Some(scan) = self.focus_cards.as_mut() {
                let scope = self.scope.as_ref().unwrap();
                #[cfg(test)]
                if scope.line.as_deref().is_some_and(exact_focus_fixture_held) {
                    return Ok(false);
                }
                let Some(cards) = scan.resume(db, scope, stopped).await? else {
                    #[cfg(test)]
                    if let Some((line, ply)) = scope.line.as_deref().zip(scan.exact_ply()) {
                        record_exact_focus_expiry(line, ply);
                    }
                    return Ok(false);
                };
                input.focus = Some((scope.clone(), cards));
                self.focus_cards = None;
            }
            if let Some(capture) = self.authored.as_mut() {
                let Some(authored) = capture.resume(db, stopped).await? else {
                    return Ok(false);
                };
                self.bytes = authored.bytes;
                input.authored = Some(authored);
                self.authored = None;
            }
            let scoped = input.focus.is_some();
            let count = input.focus.as_ref().map_or_else(
                || input.authored.as_ref().unwrap().keys.len(),
                |(_, cards)| cards.len(),
            );
            while self.member < count {
                if stopped().await {
                    return Ok(false);
                }
                let end = (self.member + BATCH).min(count);
                let mut focused = HashSet::new();
                let mut bytes = self.bytes;
                let page: Vec<String> = if let Some((_, cards)) = &input.focus {
                    let page = &cards[self.member..end];
                    bytes += page.iter().map(|entry| entry.card.len() + size_of::<focus::FocusCard>()).sum::<usize>();
                    ensure!(bytes <= CAPTURE_BYTES, Preparing);
                    focused.extend(page.iter().filter(|entry| entry.teachable).map(|entry| entry.card.clone()));
                    page.iter().map(|entry| entry.card.clone()).collect()
                } else {
                    input.authored.as_ref().unwrap().keys[self.member..end].to_vec()
                };
                let page: Vec<_> = page.iter().collect();
                let focused = focused.iter().map(String::as_str).collect();
                input.read_member_page(db, day, &page, &focused, scoped, self.priority, false, &mut bytes)?;
                self.bytes = bytes;
                self.member = end;
            }
            if let Some(previous) = &self.prior_rank {
                let budget = if scoped || self.combined_budget { CAPTURE_BYTES - self.bytes } else { CAPTURE_BYTES };
                loop {
                    if stopped().await {
                        return Ok(false);
                    }
                    let exhausted = if let Some(scope) = &self.scope {
                        let page = crate::opening_catalog::daily_reads::scope_cards_after(
                            db, &scope.repertoire, &scope.color, &self.rank_after,
                        )?;
                        let mut rank = db.prepare_cached(
                            "SELECT ordinal FROM daily_opening_order WHERE (day,card_id)=(?1,?2)",
                        )?;
                        let mut ranked = Vec::new();
                        for (card, published) in &page {
                            if *published
                                && let Some(ordinal) = rank.query_row((previous, card), |row| row.get(0)).optional()?
                            {
                                ranked.push((card.clone(), ordinal));
                            }
                        }
                        capture_ranks(input, ranked, &mut self.rank_bytes, budget)?;
                        if let Some((card, _)) = page.last() {
                            self.rank_after.clone_from(card);
                        }
                        page.is_empty()
                    } else {
                        let page = saved_rank_page(db, previous, &self.rank_after)?;
                        let exhausted = page.len() < BATCH;
                        if let Some((card, _)) = page.last() {
                            self.rank_after.clone_from(card);
                        }
                        capture_ranks(input, page, &mut self.rank_bytes, budget)?;
                        exhausted
                    };
                    if exhausted {
                        break;
                    }
                }
            }
            let bytes = self.score_bytes.get_or_insert(self.bytes + self.rank_bytes);
            if !input.resume_scores(db, day, bytes, &mut self.score_cursor, stopped).await? {
                return Ok(false);
            }
            input.limit = day.opening_limit.saturating_sub(charged(db, day, "opening")?);
            let mut input = self.rows.take().unwrap();
            self.compile = Some(Box::pin(async move {
                let steps = std::cell::Cell::new(0);
                let batch = cpu_batch();
                let checkpoint = async || {
                    cooperate(&steps, batch).await;
                    false
                };
                if let Some((scope, cards)) = &mut input.focus
                    && scope.line.is_none()
                {
                    order_focus_cards(cards, &input.saved_order, &checkpoint).await?;
                }
                input.compile_resumable(checkpoint, || false).await
            }));
        }
        Ok(true)
    }

    async fn compile(&mut self, stopped: &impl AsyncFn() -> bool) -> Result<Option<Openings>> {
        let compile = self.compile.as_mut().unwrap();
        while !stopped().await {
            match compile.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())) {
                Poll::Pending => {}
                Poll::Ready(result) => return result.map(Some),
            }
        }
        Ok(None)
    }
}

fn capture_ranks(
    input: &mut Openings<AuthoredRows>,
    page: Vec<(String, usize)>,
    bytes: &mut usize,
    budget: usize,
) -> Result<()> {
    for (card, ordinal) in page {
        let cost = super::ordinal_bytes(&card);
        *bytes += cost;
        ensure!(*bytes <= budget, Preparing);
        input.credit_saved_order(cost);
        input.saved_order.insert(card, ordinal);
    }
    Ok(())
}

fn cpu_batch() -> usize {
    #[cfg(test)]
    if INPUT_EXPIRY_FIXTURE.with(|slot| slot.borrow().is_some()) {
        return 1;
    }
    32
}

async fn cooperate(steps: &std::cell::Cell<usize>, batch: usize) {
    let next = steps.get() + 1;
    steps.set(next % batch);
    if next == batch {
        let mut pending = true;
        poll_fn(|_| {
            if std::mem::take(&mut pending) { Poll::Pending } else { Poll::Ready(()) }
        }).await;
    }
}

pub(super) struct OrdinaryPublication {
    basis: OrdinaryBasis,
    fresh: bool,
    head: i64,
    input: Option<InitialInput>,
    publication: Option<Publication>,
}

pub(super) async fn turn_ordinary(
    tx: Transaction<'_>,
    preparation: Preparation<'_>,
    day: Day,
    clock: Clock,
    scope: Option<focus::Scope>,
    active: &mut Option<Work>,
    deadline: Instant,
    quantum: &Quantum,
) -> Result<bool> {
    let basis = OrdinaryBasis::capture(&tx, &day, &clock, scope.clone())?;
    let reuse = matches!(active.as_ref(), Some(Work::Ordinary(work))
        if work.basis == basis && work.fresh == day.fresh
            && work.head == day.opening_head);
    if !reuse {
        *active = Some(Work::Ordinary(Box::new(OrdinaryPublication {
            basis: basis.clone(),
            fresh: day.fresh,
            head: day.opening_head,
            input: Some(InitialInput::new(&tx, None, &day, &clock, scope.clone())?),
            publication: None,
        })));
    }
    let Some(Work::Ordinary(work)) = active.as_mut() else { unreachable!() };
    if let Some(input) = work.input.as_ref() {
        let exact = scope.as_ref().is_some_and(|scope| scope.line.is_some());
        let previous = if exact { None } else { saved_rank_day(&tx, &day, &clock)? };
        if input.prior_rank.as_deref() != previous {
            work.input = Some(InitialInput::new(&tx, None, &day, &clock, scope.clone())?);
        }
    }

    #[cfg(test)]
    let budget = std::cell::Cell::new(0);
    let stopped = async || {
        #[cfg(test)]
        if expires_input_fixture(&budget) {
            return true;
        }
        quantum.checkpoint().await;
        preparation.stopped(deadline)
    };
    if let Some(input) = work.input.as_mut() {
        let captured = match input.resume(&tx, &day, &stopped).await {
            Ok(Some(input)) => input,
            Ok(None) => return Ok(true),
            Err(error) => {
                if !super::interrupted(&error) {
                    *active = None;
                }
                return Err(error);
            }
        };
        let mut publication = Publication::new(Rc::new(captured), Rc::default(), None, &day, &clock);
        publication.comparison.unchanged = Some(false);
        work.publication = Some(publication);
        work.input = None;
    }
    tx.commit()?;
    let publication = work.publication.as_mut().unwrap();
    if let Some(build) = publication.build.as_mut() {
        while !stopped().await {
            match build.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())) {
                Poll::Pending => {}
                Poll::Ready((_, draft)) => {
                    publication.draft = Some(Arc::new(draft));
                    break;
                }
            }
        }
        if publication.draft.is_none() {
            return Ok(true);
        }
        publication.build = None;
    }
    let stage_basis = StageBasis::Ordinary(basis);
    match publication.stage(preparation, &day, &stage_basis, &[], deadline, quantum).await {
        Ok(true) => {}
        Ok(false) => return Ok(true),
        Err(error) if error.is::<PublicationStale>() => {
            *active = None;
            return Ok(true);
        }
        Err(error) => return Err(error),
    }
    if stopped().await {
        return Ok(true);
    }
    let draft = publication.draft.as_ref().unwrap().clone();
    #[cfg(test)]
    hold_publication(draft.version, preparation, false).await;
    preparation.write_resumable(Instant::now() + Duration::from_secs(2), move |db| {
        let tx = db.transaction_with_behavior(Immediate)?;
        if stage_basis.current(&tx, day.opening_head, day.fresh)?
            && publish_slots(&tx, &day, &draft)?
        {
            tx.commit()?;
        }
        Ok(())
    }).await?;
    *active = None;
    Ok(true)
}

pub(super) async fn turn(
    db: &Connection,
    tx: Transaction<'_>,
    preparation: Preparation<'_>,
    day: Day,
    clock: Clock,
    active: &mut Option<Work>,
    read_deadline: Instant,
    quantum: &Quantum,
) -> Result<bool> {
    let stopped = || preparation.stopped(read_deadline);
    let checkpoint = async || {
        quantum.checkpoint().await;
        stopped()
    };
    let basis = Basis::current(&tx)?.context("Missing opening priority basis")?;
    let reuse = match active.as_ref() {
        Some(Work::Preparing(pass)) => pass.basis == basis
            && pass.fresh_order == day.fresh
            && pass.publication.as_ref().is_none_or(|publication| publication.opening_head == day.opening_head),
        Some(Work::Capturing(input)) => input.basis.as_ref() == Some(&basis) && input.fresh == day.fresh
            && input.head == day.opening_head
            && input.prior_rank.as_deref() == saved_rank_day(&tx, &day, &clock)?,
        _ => false,
    };
    if !reuse {
        *active = Some(Work::Capturing(Box::new(InitialInput::new(&tx, Some(basis.clone()), &day, &clock, None)?)));
    }
    if let Some(Work::Capturing(input)) = active.as_mut() {
        #[cfg(test)]
        let work = std::cell::Cell::new(0);
        let input_checkpoint = async || {
            #[cfg(test)]
            if expires_input_fixture(&work) {
                return true;
            }
            checkpoint().await
        };
        let rows = match input.resume(&tx, &day, &input_checkpoint).await {
            Ok(Some(rows)) => rows,
            Ok(None) => {
                #[cfg(test)]
                if input.compile.is_some() && work.get() > 12 {
                    INPUT_EXPIRY_FIXTURE.with(|slot| {
                        if let Some(fixture) = slot.borrow().as_ref() {
                            fixture.compile_expiries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    });
                }
                return Ok(true);
            }
            Err(error) => {
                if !super::interrupted(&error) {
                    *active = None;
                }
                return Err(error);
            }
        };
        let pass = Pass::new(
            basis.clone(), rows, day.fresh, input.schedule_floor, input.published, input.through,
        );
        *active = Some(Work::Preparing(Box::new(pass)));
    }
    let Some(Work::Preparing(pass)) = active.as_mut() else {
        unreachable!("completed priority input has a preparation pass");
    };
    if pass.done {
        return Ok(false);
    }
    if pass.publication.is_none() && pass.roots.is_empty() && pass.pending_updates.is_empty() {
        let Some(page) = pass.root_scan.resume(&tx, pass.cursor, &checkpoint).await? else {
            return Ok(true);
        };
        pass.exhausted = page.is_empty();
        pass.roots = page.into();
    }
    tx.commit()?;
    if pass.publication.is_none() && pass.pending_updates.is_empty() {
        match pass.advance(stopped, quantum, day.opening_limit == 0).await {
            Ok(updates) => pass.pending_updates = updates,
            Err(error) => {
                *active = None;
                return Err(error);
            }
        }
    }
    if stopped() {
        return Ok(true);
    }
    let write_deadline = || Instant::now() + Duration::from_secs(2);
    // Save the completion proof before Study can consume newly published slots.
    if !save_updates_from(preparation, &basis, &pass.pending_updates, &mut pass.update_cursor, write_deadline(), None).await? {
        *active = None;
        return Ok(true);
    }
    pass.pending_updates.clear();
    pass.update_cursor = 0;
    // A newer commitment snapshot can lose the exact proof stamp without
    // invalidating the lane's order. Revisit the covered goals before a
    // partial reconstruction is allowed to replace their selected slots.
    if pass.published.is_none() && pass.cursor < pass.published_through && !pass.exhausted {
        return Ok(true);
    }
    // Reconstructing after restart or a fresh rank must never replace a valid
    // later-page prefix with a shorter locally recomputed prefix.
    if pass
        .published
        .is_none_or(|old| old < pass.prefix.len())
    {
        if pass.publication.is_none() {
            pass.publication = Some(Publication::new(
                pass.input.clone(), pass.prefix.clone(), pass.base_order.take(), &day, &clock,
            ));
        }
        let publication = pass.publication.as_mut().unwrap();
        if let Some(build) = publication.build.as_mut() {
            while !checkpoint().await {
                match build.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())) {
                    Poll::Pending => continue,
                    Poll::Ready((order, draft)) => {
                        pass.base_order = Some(order);
                        publication.draft = Some(Arc::new(draft));
                        break;
                    }
                }
            }
            if publication.draft.is_none() {
                return Ok(true);
            }
            publication.build = None;
        }
        if publication.comparison.unchanged.is_none() {
            let result = publication.comparison.resume(
                db, &day, &clock, publication.draft.as_ref().unwrap(),
                &pass.input.introduced, &checkpoint,
            ).await?;
            if result.is_none() {
                return Ok(true);
            }
            publication.comparison.unchanged = result;
        }
        let unchanged = publication.comparison.unchanged.unwrap();
        #[cfg(test)]
        if FINAL_WRITER_FIXTURE.with(|slot| slot.borrow().as_ref().is_some_and(|fixture|
            fixture.load(std::sync::atomic::Ordering::SeqCst) == 3
        )) {
            assert!(Arc::strong_count(publication.draft.as_ref().unwrap()) > 1,
                "Expired writer callback did not hold the staged draft at retry");
        }
        match publication.stage(preparation, &day, &StageBasis::Priority(basis.clone()), &pass.prefix, read_deadline, quantum).await {
            Ok(true) => {}
            Ok(false) => return Ok(true),
            Err(error) if error.is::<PublicationStale>() => {
                *active = None;
                return Ok(true);
            }
            Err(error) => return Err(error),
        }
        if stopped() {
            return Ok(true);
        }
        #[cfg(test)]
        let final_fixture = FINAL_WRITER_FIXTURE.with(|slot| slot.borrow().clone());
        #[cfg(test)]
        if let Some(fixture) = &final_fixture {
            use std::sync::atomic::Ordering::SeqCst;
            let _ = fixture.compare_exchange(0, 1, SeqCst, SeqCst);
            let _ = fixture.compare_exchange(3, 4, SeqCst, SeqCst);
            while fixture.load(SeqCst) == 1 {
                if preparation.stopped(read_deadline) {
                    return Ok(true);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let (inline, generation) = if publication.prefix_offset == 0 {
            (String::from_utf8(publication.payload.clone())?, 0)
        } else {
            ("[]".into(), publication.generation.unwrap())
        };
        let draft = publication.draft.as_ref().unwrap().clone();
        let draft_version = draft.version;
        let stage = publication.generation;
        let draft = (!unchanged).then_some(draft);
        let published_basis = basis.clone();
        let through = pass.cursor.max(pass.published_through);
        let final_deadline = write_deadline();
        #[cfg(test)]
        let final_deadline = if final_fixture.as_ref().is_some_and(|fixture| {
            fixture.load(std::sync::atomic::Ordering::SeqCst) == 2
        }) {
            Instant::now() + Duration::from_millis(100)
        } else {
            final_deadline
        };
        let outcome = preparation.write_resumable(final_deadline, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            if super::day_at(chrono::Utc::now().timestamp())? != day.key
                || Basis::current(&tx)?.as_ref() != Some(&published_basis)
                || super::day(&tx, &day.key)?.is_none_or(|current| {
                    current.fresh != day.fresh
                        || current.opening_head != day.opening_head
                        || unchanged && current.openings != Some(draft_version)
                })
            {
                return Ok(false);
            }
            if let Some(stage) = stage {
                let live: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM daily_new_stage WHERE generation=?1 AND expires>?2)",
                    (stage, chrono::Utc::now().timestamp()), |row| row.get(0),
                )?;
                if !live {
                    return Ok(false);
                }
            }
            let before = tx.total_changes();
            if let Some(draft) = &draft
                && !publish_slots(&tx, &day, draft)?
            {
                return Ok(false);
            }
            goals::publish_prefix(&tx, &published_basis, &inline, generation, through)?;
            ensure!(
                tx.total_changes() - before <= 128,
                "priority opening publication exceeds write bound"
            );
            tx.commit()?;
            Ok(true)
        }).await;
        #[cfg(test)]
        if let Some(fixture) = &final_fixture
            && outcome.as_ref().is_err_and(|error| error.is::<crate::writer::Unavailable>())
        {
            use std::sync::atomic::Ordering::SeqCst;
            let _ = fixture.compare_exchange(2, 3, SeqCst, SeqCst);
        }
        if !outcome? {
            *active = None;
            return Ok(true);
        }
        pass.publication = None;
        pass.published = Some(pass.prefix.len());
        pass.published_through = through;
    } else if pass.cursor > pass.published_through {
        let through = pass.cursor;
        if !preparation.write_resumable(write_deadline(), move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            if Basis::current(&tx)?.as_ref() != Some(&basis) {
                return Ok(false);
            }
            goals::advance_projection(&tx, through)?;
            tx.commit()?;
            Ok(true)
        }).await? {
            *active = None;
            return Ok(true);
        }
        pass.published_through = through;
    }
    pass.done = pass.exhausted;
    Ok(true)
}

async fn save_updates_from(
    preparation: Preparation<'_>,
    basis: &Basis,
    updates: &[Update],
    cursor: &mut usize,
    deadline: Instant,
    addition: Option<&AdditionBasis>,
) -> Result<bool> {
    while *cursor < updates.len() {
        let remaining = &updates[*cursor..];
        let mut bytes = 0;
        let count = remaining
            .iter()
            .take(BATCH)
            .take_while(|update| {
                bytes += 15 * 1024 + update.completion_cards.as_ref().map_or(0, Vec::len);
                bytes <= 544 * 1024
            })
            .count();
        ensure!(
            count > 0,
            "Opening priority witness exceeds its transaction budget"
        );
        let batch = remaining[..count].to_vec();
        let basis = basis.clone();
        let addition = addition.cloned();
        if !preparation.write_resumable(deadline, move |db| {
            let tx = db.transaction_with_behavior(Immediate)?;
            if super::day_at(chrono::Utc::now().timestamp())? != basis.day
                || match &addition { Some(addition) => !addition.current(&tx)?, None => false }
                || !goals::publish_updates(&tx, &basis, &batch)?
            {
                return Ok(false);
            }
            tx.commit()?;
            Ok(true)
        }).await? {
            return Ok(false);
        }
        *cursor += count;
    }
    Ok(true)
}

/// The proposed ceiling is separate from the published allowance in the fence.
#[derive(Clone, Eq, PartialEq)]
pub(super) struct AdditionBasis {
    basis: Basis,
    request: String,
    expires: i64,
    quantity: u32,
    head: i64,
    fresh: bool,
    charged: usize,
    prior_rank: Option<String>,
    revision: Option<i64>,
    frontier: Option<i64>,
}

impl AdditionBasis {
    pub(super) fn capture(
        db: &Connection, day: &Day, clock: &Clock, request: &str, expires: i64, quantity: u32, charged: usize,
    ) -> Result<Self> {
        let basis = Basis::current(db)?.context("Missing opening priority basis")?;
        let revision = if clock.priority == 0 { None } else { goals::published_revision(db, &basis)? };
        let frontier = if clock.priority == 0 { None } else { goals::compatible_frontier(db, &basis)? };
        Ok(Self {
            basis, request: request.to_owned(), expires, quantity, head: day.opening_head, fresh: day.fresh,
            charged, prior_rank: saved_rank_day(db, day, clock)?.map(str::to_owned), revision, frontier,
        })
    }

    pub(super) fn current(&self, db: &Connection) -> Result<bool> {
        let now = chrono::Utc::now().timestamp();
        if now >= self.expires || super::day_at(now)? != self.basis.day {
            return Ok(false);
        }
        let Some(day) = super::day(db, &self.basis.day)? else { return Ok(false); };
        if day.intake_held || day.opening_paused || day.opening_head != self.head || day.fresh != self.fresh {
            return Ok(false);
        }
        let pending = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM study_add_new
                WHERE request=?1 AND day=?2 AND expires=?3 AND quantity=?4
                  AND kind='opening' AND opening_focus IS NULL AND outcome IS NULL)",
            (&self.request, &self.basis.day, self.expires, self.quantity), |row| row.get::<_, bool>(0),
        )?;
        Ok(pending && Self::capture(
            db, &day, &super::clock(db)?, &self.request, self.expires, self.quantity, charged(db, &day, "opening")?,
        )? == *self)
    }
}

pub(super) struct Addition {
    pub(super) basis: AdditionBasis,
    input: Option<InitialInput>,
    pass: Option<Pass>,
    update_bytes: usize,
}

pub(super) enum AdditionDraft {
    Zero,
    Ready {
        draft: Arc<Draft>,
        proof: Option<(String, i64, i64)>,
    },
}

impl Addition {
    pub(super) fn new(db: &Connection, day: &Day, clock: &Clock, basis: AdditionBasis) -> Result<Self> {
        let mut input = InitialInput::new(
            db, (clock.priority != 0).then(|| basis.basis.clone()), day, clock, None,
        )?;
        input.combined_budget = true;
        Ok(Self { basis, input: Some(input), pass: None, update_bytes: 0 })
    }

    pub(super) async fn resume(
        &mut self,
        db: &Connection,
        tx: Transaction<'_>,
        preparation: Preparation<'_>,
        proposed: &Day,
        clock: &Clock,
        prior_slots: usize,
        deadline: Instant,
        quantum: &Quantum,
    ) -> Result<Option<AdditionDraft>> {
        let stopped = || preparation.stopped(deadline);
        #[cfg(test)]
        let input_work = std::cell::Cell::new(0);
        let checkpoint = async || {
            quantum.checkpoint().await;
            #[cfg(test)]
            if INPUT_EXPIRY_FIXTURE.with(|slot| {
                let fixture = slot.borrow();
                let Some(fixture) = fixture.as_ref() else { return false; };
                let step = input_work.get();
                input_work.set(step + 1);
                if step == 128 {
                    fixture.addition_expiries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                step >= 128
            }) {
                return true;
            }
            stopped()
        };
        if self.basis.revision.is_none() && self.basis.frontier.is_some() {
            return Ok(Some(AdditionDraft::Zero));
        }
        if let Some(input) = self.input.as_mut()
            && !input.capture(&tx, proposed, &checkpoint).await?
        {
            return Ok(None);
        }
        tx.commit()?;

        if let Some(input) = self.input.as_mut() {
            let Some(compiled) = input.compile(&checkpoint).await? else { return Ok(None); };
            self.pass = Some(Pass::new(
                self.basis.basis.clone(), compiled, proposed.fresh, input.schedule_floor,
                input.published, input.through,
            ));
            self.input = None;
        }
        let pass = self.pass.as_mut().unwrap();
        if clock.priority != 0 && pass.publication.is_none() {
            while !pass.exhausted && (!pass.roots.is_empty()
                || (!pass.prefix_full && pass.prefix.len() < pass.input.limit))
            {
                if checkpoint().await {
                    return Ok(None);
                }
                if pass.roots.is_empty() {
                    let tx = db.unchecked_transaction()?;
                    if !self.basis.current(&tx)? {
                        return Err(PublicationStale.into());
                    }
                    let Some(page) = pass.root_scan.resume(&tx, pass.cursor, &checkpoint).await? else {
                        return Ok(None);
                    };
                    tx.commit()?;
                    pass.exhausted = page.is_empty();
                    pass.roots = page.into();
                }
                for update in pass.advance(stopped, quantum, false).await? {
                    self.update_bytes += serde_json::to_vec(&update.summary)?.len()
                        + update.completion_cards.as_ref().map_or(0, Vec::len);
                    ensure!(self.update_bytes <= CAPTURE_BYTES, "Opening priority evidence exceeds its byte budget");
                    pass.pending_updates.push(update);
                }
            }
            if pass.published.is_some_and(|count| pass.prefix.len() < count)
                || (pass.cursor < pass.published_through && !pass.exhausted)
            {
                return Ok(Some(AdditionDraft::Zero));
            }
        }
        let publication = pass.publication.get_or_insert_with(|| {
            let mut publication = Publication::new(
                pass.input.clone(), pass.prefix.clone(), None, proposed, clock,
            );
            publication.comparison.unchanged = Some(false);
            publication
        });
        if let Some(build) = publication.build.as_mut() {
            while !checkpoint().await {
                if let Poll::Ready((_, draft)) =
                    build.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                {
                    publication.draft = Some(Arc::new(draft));
                    publication.build = None;
                    break;
                }
            }
        }
        let Some(draft) = publication.draft.as_ref() else { return Ok(None); };
        if draft.selected.len() <= prior_slots {
            return Ok(Some(AdditionDraft::Zero));
        }
        if !publication.stage(
            preparation, proposed, &StageBasis::Addition(Box::new(self.basis.clone())),
            &pass.prefix, deadline, quantum,
        ).await? {
            return Ok(None);
        }
        if !save_updates_from(
            preparation, &self.basis.basis, &pass.pending_updates, &mut pass.update_cursor,
            deadline, Some(&self.basis),
        ).await? {
            return Err(PublicationStale.into());
        }
        let proof = if clock.priority == 0 {
            None
        } else {
            let (inline, generation) = if publication.prefix_offset == 0 {
                (String::from_utf8(publication.payload.clone())?, 0)
            } else {
                ("[]".into(), publication.generation.unwrap())
            };
            Some((inline, generation, pass.cursor.max(pass.published_through)))
        };
        #[cfg(test)]
        hold_publication(clock.openings, preparation, true).await;
        Ok(Some(AdditionDraft::Ready { draft: publication.draft.as_ref().unwrap().clone(), proof }))
    }
}

pub(super) fn stale_addition(error: &anyhow::Error) -> bool {
    error.is::<PublicationStale>()
}

pub(super) fn discard_addition(error: &anyhow::Error) -> bool {
    !super::interrupted(error) && !error.is::<crate::writer::Unavailable>()
        && !error.is::<OpeningProjectionExpired>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opening_priority::PrefixScan;
    use std::cell::Cell;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_priority_allowance_publishes_and_refills_a_bounded_prefix() -> Result<()> {
        use super::super::{Lane, add_new, commit_slot, order, refresh_parent, turn};
        use crate::{Database, catalog, chess, db, queue_store, writer::Writer};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("large-priority.sqlite3");
        let mut db = Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        let day_key = super::super::day_at(now)?;
        db.execute("UPDATE new_opening_settings SET opening_limit=2,tactic_limit=0", [])?;
        for (name, moves) in [("Main line", &["e2e4", "e7e5", "g1f3"][..]), ("Later goal", &["d2d4"][..])] {
            catalog::save_opening(&db, &catalog::OpeningInput {
                name: name.into(),
                color: "white".into(),
                start_at: 0,
                route: chess::Route {
                    fen: chess::fen(&chess::position("")?),
                    moves: moves.iter().map(|movement| (*movement).to_owned()).collect(),
                },
            }, None)?;
        }
        while !queue_store::seed_batch(&mut db)? {}
        super::super::prepare_test_day(&mut db, now)?;
        let card = |movement: &str| db.query_row(
            "SELECT id FROM cards WHERE answers=json_array(?1)",
            [movement], |row| row.get::<_, String>(0),
        );
        let first = card("e2e4")?;
        let next = card("g1f3")?;
        let later = card("d2d4")?;
        for target in [&next, &later] {
            let epoch = crate::opening_catalog::reply_epoch(&db, target)?.context("Missing reply")?;
            goals::join(&db, target, epoch)?;
        }
        let dataset = db::dataset(&db)?;
        let writer = Writer::start(db, None)?;
        let make_turn = |lane| tokio::task::block_in_place(|| PREFIX_WINDOW_FIXTURE.with(|limit| {
            let previous = limit.replace(Some(300));
            let result = turn(&path, &writer, now, lane, &mut None);
            limit.set(previous);
            result
        }));
        let check_prefix = |read: &Connection, expected: &str| -> Result<()> {
            let basis = Basis::current(read)?.context("Missing basis")?;
            let mut scan = PrefixScan::bounded(300);
            let prefix = crate::daily_plan::complete_inline(scan.resume(read, &basis, &async || false))?
                .flatten().context("Missing published prefix")?;
            assert_eq!(prefix, vec![Proof { card: expected.into(), parents: vec![] }]);
            assert_eq!(order::peek_test(read, now)?, Some((expected.into(), "opening".into())));
            Ok(())
        };

        make_turn(Lane::Openings)?;
        check_prefix(&Database::read(&path)?, &first)?;

        let retained = vec![Proof { card: first.clone(), parents: vec![] },
            Proof { card: next.clone(), parents: vec![first.clone()] }];
        let encoded = serde_json::to_string(&retained)?;
        let revision = writer.submit(false, move |db| {
            let basis = Basis::current(db)?.context("Missing basis")?;
            goals::publish_prefix(db, &basis, &encoded, 0, 2)?;
            goals::published_revision(db, &basis)
        })?.wait().await?;
        for (index, request) in ["e0000000000000000000000000000000", "e1000000000000000000000000000000"]
            .into_iter().enumerate()
        {
            if index == 1 {
                let key = day_key.clone();
                writer.submit(false, move |db| {
                    db.execute("UPDATE daily_day SET commitments=commitments+1 WHERE day=?1", [&key])?;
                    Ok(())
                })?.wait().await?;
            }
            let read = Database::read(&path)?;
            let before = super::super::day(&read, &day_key)?.context("Missing day")?;
            drop(read);
            let command = || serde_json::from_value(json!({
                "dataset":dataset, "day":day_key, "request":request, "kind":"opening", "quantity":1
            }));
            let original = command()?;
            writer.submit(false, move |db| add_new::submit(db, original, now))?.wait().await?;
            if index == 0 {
                make_turn(Lane::AddNew)?;
            } else {
                use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

                let read = Database::read(&path)?;
                read.authorizer(Some(|context: AuthContext<'_>| match context.action {
                    AuthAction::Read { table_name: "opening_catalog_head" | "opening_priority", .. } =>
                        Authorization::Deny,
                    _ => Authorization::Allow,
                }));
                let (_running, stop) = tokio::sync::watch::channel(false);
                let preparation = Preparation::Required(&writer, &stop);
                assert!(add_new::turn(&read, preparation, now, add_new::Kind::Opening, &Quantum::default()).await?);
            }
            let replay = command()?;
            assert!(matches!(writer.submit(false, move |db| add_new::submit(db, replay, now))?
                .wait().await?, add_new::Reply::Added { added: 0 }));
            let read = Database::read(&path)?;
            let after = super::super::day(&read, &day_key)?.context("Missing day")?;
            assert_eq!((after.opening_limit, after.opening_head), (before.opening_limit, before.opening_head));
            let unchanged_revision: Option<i64> = read.query_row("SELECT revision FROM opening_priority_projection", [], |row| row.get(0)).optional()?;
            assert_eq!(revision, unchanged_revision);
        }
        let encoded = serde_json::to_string(&retained[..1])?;
        writer.submit(false, move |db| {
            let basis = Basis::current(db)?.context("Missing basis")?;
            goals::publish_prefix(db, &basis, &encoded, 0, 2)
        })?.wait().await?;

        let request = "f0000000000000000000000000000000";
        let command = serde_json::from_value(json!({
            "dataset":dataset, "day":day_key, "request":request, "kind":"opening", "quantity":1
        }))?;
        writer.submit(false, move |db| add_new::submit(db, command, now))?.wait().await?;
        make_turn(Lane::AddNew)?;
        let read = Database::read(&path)?;
        assert!(matches!(add_new::status(&read, request, &dataset)?, add_new::Reply::Added { added: 1 }));
        assert_eq!(super::super::day(&read, &day_key)?.unwrap().opening_limit, 3);
        check_prefix(&read, &first)?;
        drop(read);

        writer.submit(false, move |db| {
            let tx = db.transaction()?;
            commit_slot(&tx, &first, now)?;
            tx.execute("INSERT INTO learning VALUES(?1,1.0,1.0,?2,?3)", (&first, now, now + 86_400))?;
            refresh_parent(&tx, &first, now)?;
            tx.commit()?;
            Ok(())
        })?.wait().await?;
        make_turn(Lane::Openings)?;
        let read = Database::read(&path)?;
        check_prefix(&read, &next)?;
        assert_eq!(super::super::day(&read, &day_key)?.unwrap().opening_limit, 3);
        Ok(())
    }

    #[tokio::test]
    async fn retained_priority_prefix_capture_finishes_before_authored_input_reads() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("priority-captures.sqlite3");
        let mut db = crate::Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        let day_key = super::super::day_at(now)?;
        super::super::open_day(&mut db, &day_key, now)?;
        let basis = Basis::current(&db)?.context("Missing basis")?;
        let generation = stage_allocation(day_key.clone(), "opening")(&mut db)?;
        let proof = [Proof { card: "goal".into(), parents: vec!["prior".into()] }];
        for (ordinal, chunk) in serde_json::to_vec(&proof)?.chunks(1).enumerate() {
            db.execute("INSERT INTO daily_new_prefix VALUES(?1,?2,?3)", (generation, ordinal, chunk))?;
        }
        goals::publish_prefix(&db, &basis, "[]", generation, 1)?;
        drop(db);

        let db = crate::Database::read(&path)?;
        let day = super::super::day(&db, &day_key)?.context("Missing Study day")?;
        let clock = super::super::clock(&db)?;
        let mut input = InitialInput::new(&db, Some(basis), &day, &clock, None)?;
        db.authorizer(Some(|context: AuthContext<'_>| match context.action {
            AuthAction::Read { table_name: "opening_catalog_head", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let steps = Cell::new(0);
        assert!(input.resume(&db, &day, &async || {
            steps.set(steps.get() + 1);
            steps.get() > 4
        }).await?.is_none());
        assert!(input.prefix_scan.is_some());
        assert!(input.published.is_none());

        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert!(input.resume(&db, &day, &async || false).await?.is_some());
        assert!(input.prefix_scan.is_none());
        assert_eq!(input.published, Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn waiting_priority_slot_comparison_seeks_by_ordinal_on_fresh_and_upgraded_databases() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        let files = tempfile::tempdir()?;
        for upgraded in [false, true] {
            let path = files.path().join(if upgraded { "prior.sqlite3" } else { "fresh.sqlite3" });
            if upgraded {
                let predecessor = crate::Database::predecessor(&path, 81)?;
                predecessor.execute_batch(
                    "CREATE INDEX daily_new_priority_ordinal ON daily_new(card_id);",
                )?;
                drop(predecessor);
                ensure!(crate::Database::migrate_games(&path).is_err(), "Expected index setup failure");
                let predecessor = Connection::open(&path)?;
                assert_eq!(crate::Database::version(&predecessor)?, 81);
                ensure!(!predecessor.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='game_payload_migration')",
                    [], |row| row.get::<_, bool>(0),
                )?);
                predecessor.execute_batch("DROP INDEX daily_new_priority_ordinal")?;
                drop(predecessor);
                crate::Database::migrate_games(&path)?;
            }
            let mut db = crate::Database::init(&path)?;
            let now = chrono::Utc::now().timestamp();
            let key = super::super::day_at(now)?;
            super::super::open_day(&mut db, &key, now)?;
            let clock = super::super::clock(&db)?;
            db.execute("UPDATE daily_day SET opening_new_head=99,openings_version=?2,opening_order='standard'
                WHERE day=?1", (&key, clock.openings))?;
            let day = super::super::day(&db, &key)?.context("Missing Study day")?;
            let seed = |first: usize, last: usize, fixed_ordinal: Option<usize>| -> Result<()> {
                db.execute(
                    "WITH RECURSIVE ids(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM ids WHERE i<?2)
                     INSERT INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version)
                     SELECT 'comparison-'||i,'opening','Waiting','white','','position-'||i,'[]','fixture','v' FROM ids",
                    (first, last),
                )?;
                db.execute(
                    "WITH RECURSIVE ids(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM ids WHERE i<?2)
                     INSERT INTO daily_new SELECT ?3,'comparison-'||i,'opening',coalesce(?4,i),1,
                         '[\"parent\"]',1,0,99 FROM ids",
                    (first, last, &key, fixed_ordinal),
                )?;
                Ok(())
            };
            seed(5000, 5001, Some(5000))?;
            let draft = Draft {
                selected: (5000..=5001).map(|index| (super::super::Selection {
                    card: format!("comparison-{index}"), waiting_on: vec!["parent".into()],
                }, 1)).collect(),
                kind: "opening", version: clock.openings, source: "standard",
                priority: clock.priority, staged: None,
            };
            if upgraded {
                db.execute(
                    "INSERT INTO daily_new
                     SELECT day,card_id,kind,ordinal,availability_version,parents,waiting,committed,0
                     FROM daily_new WHERE day=?1 AND generation=99",
                    [&key],
                )?;
                db.execute("UPDATE daily_day SET opening_new_head=0 WHERE day=?1", [&key])?;
                let legacy = crate::Database::read(&path)?;
                let retained = super::super::day(&legacy, &key)?.context("Missing retained Study day")?;
                assert_eq!(retained.opening_head, 0);
                assert!(retained.openings_ready(&clock));
                legacy.authorizer(Some(|event: AuthContext<'_>| match event.action {
                    AuthAction::Read { table_name: "daily_new", .. } => Authorization::Deny,
                    _ => Authorization::Allow,
                }));
                assert_eq!(SlotComparison::default()
                    .resume(&legacy, &retained, &clock, &draft, &HashSet::new(), &async || false)
                    .await?, Some(false));
                db.execute("UPDATE daily_day SET opening_new_head=99 WHERE day=?1", [&key])?;
            }
            let measure = async || -> Result<usize> {
                let mut scan = SlotComparison { ordinal: 4999, ..SlotComparison::default() };
                let calls = Arc::new(AtomicUsize::new(0));
                let meter = calls.clone();
                db.progress_handler(1, Some(move || { meter.fetch_add(1, Relaxed); false }));
                let result = scan.resume(&db, &day, &clock, &draft, &HashSet::new(), &async || false).await;
                db.progress_handler(0, None::<fn() -> bool>);
                assert_eq!(result?, Some(true));
                assert_eq!(scan.selected, 2);
                Ok(calls.load(Relaxed))
            };
            let initial = measure().await?;
            seed(0, 2047, None)?;
            let grown = measure().await?;
            eprintln!("{} waiting slot comparison VM: {initial} to {grown}",
                if upgraded { "Upgraded" } else { "Fresh" });
            ensure!(grown <= initial + 40 && grown <= 250, "Waiting slot comparison grew with unrelated rows");
            let plan = db.prepare(&format!("EXPLAIN QUERY PLAN {COMPARE_SLOT_SQL}"))?
                .query_map((&key, 99, 4999, ""), |row| row.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ensure!(plan.iter().any(|step| step.contains("daily_new_priority_ordinal")), "{plan:?}");
            ensure!(plan.iter().all(|step| !step.contains("TEMP B-TREE")), "{plan:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn published_priority_prefix_resumes_chunks_and_json_tokens_across_deadlines() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::Database::init(&files.path().join("prefix.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let key = super::super::day_at(now)?;
        super::super::open_day(&mut db, &key, now)?;
        let basis = Basis::current(&db)?.context("Missing priority basis")?;
        let generation = stage_allocation(key, "opening")(&mut db)?;
        let expected = vec![Proof { card: "quoted \" and ☃".into(), parents: vec!["required".into()] }; 6];
        for (ordinal, chunk) in serde_json::to_vec(&expected)?.chunks(7).enumerate() {
            db.execute("INSERT INTO daily_new_prefix VALUES(?1,?2,?3)", (generation, ordinal, chunk))?;
        }
        goals::publish_prefix(&db, &basis, "[]", generation, 3)?;
        let mut scan = PrefixScan::default();
        for round in 0..100 {
            let work = Cell::new(0);
            let tx = db.unchecked_transaction()?;
            assert_eq!(Basis::current(&tx)?.as_ref(), Some(&basis));
            let result = scan.resume(&tx, &basis, &async || {
                work.set(work.get() + 1);
                work.get() > 3
            }).await?;
            tx.commit()?;
            if let Some(prefix) = result {
                assert!(round > 2);
                assert_eq!(prefix, Some(expected));
                return Ok(());
            }
        }
        anyhow::bail!("The retained prefix failed to advance across read deadlines");
    }

    #[tokio::test]
    async fn solved_priority_proof_keeps_partial_observation_private_across_deadlines() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = crate::Database::init(&files.path().join("proof.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        let key = super::super::day_at(now)?;
        super::super::open_day(&mut db, &key, now)?;
        let day = super::super::day(&db, &key)?.context("Missing Study day")?;
        let clock = super::super::clock(&db)?;
        let input = super::super::openings(&db, &day, &clock)?;
        let basis = Basis::current(&db)?.context("Missing priority basis")?;
        let mut pass = Pass::new(basis, input, day.fresh, clock.sequence, None, 0);
        let proof: Vec<_> = (0..25).map(|index| Proof {
            card: format!("proof-{index}"),
            parents: (index != 0).then(|| format!("proof-{}", index - 1)).into_iter().collect(),
        }).collect();
        Rc::get_mut(&mut pass.input).unwrap().limit = proof.len();
        for entry in &proof {
            Rc::get_mut(&mut pass.input).unwrap().priority_available.insert(entry.card.clone(), 1);
        }
        let target = proof.last().unwrap().card.clone();
        let expected_hash = blake3::hash(&serde_json::to_vec(&proof)?).to_hex().to_string();
        let expected_cards = serde_json::to_vec(&proof.iter().map(|entry| &entry.card).collect::<Vec<_>>())?;
        pass.roots.push_back(Goal { id: 7, target: target.clone(), current: true, witnessed: false });
        pass.observation = Some(Observation::new(&pass, &target, proof.clone(), false));
        let quantum = Quantum::default();
        for _ in 0..3 {
            let work = Cell::new(0);
            let updates = pass.advance(|| { work.set(work.get() + 1); work.get() > 7 }, &quantum, false).await?;
            assert!(updates.is_empty());
            assert!(pass.prefix.is_empty());
            assert_eq!(pass.cursor, 0);
        }
        let updates = pass.advance(|| false, &quantum, false).await?;
        let [update] = updates.as_slice() else {
            anyhow::bail!("Expected one completed observation");
        };
        assert_eq!(update.summary["proof_fingerprint"], expected_hash);
        assert_eq!(update.completion_cards.as_deref(), Some(expected_cards.as_slice()));
        assert_eq!(*pass.prefix, proof);
        assert_eq!(pass.cursor, 7);
        Ok(())
    }
}
