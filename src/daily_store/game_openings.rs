//! Queue's durable obligations for verified Game opening departures.
pub(crate) mod correction_count;
use super::{
    Preparing, Quantum,
    focus::Scope,
    opening_pass::{Member, Pass, Payload},
    order::{self, Entry, GAME_ORDINAL},
};
use crate::{
    catalog, chess,
    opening_catalog::{self, MissRoute, daily_reads, study_content},
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::BTreeMap, time::{Duration, Instant}};

const PAGE: usize = 12;
const MAX_PREFIX_BYTES: usize = 16 * 1024;
const TURN_BUDGET: Duration = Duration::from_millis(500);
const WRITE_BUDGET: Duration = Duration::from_millis(25);
const CAPTURE_BUDGET: Duration = TURN_BUDGET.saturating_sub(WRITE_BUDGET.saturating_mul(2));
const CAPTURE_BYTES: usize = 1024 * 1024;

pub(crate) fn accept(
    db: &Connection,
    target: &str,
    epoch: i64,
    route: &MissRoute,
) -> Result<(i64, bool)> {
    let prefix = serde_json::to_string(route)?;
    ensure!(
        prefix.len() <= MAX_PREFIX_BYTES
            && !route.moves.is_empty()
            && route.moves.len() <= chess::MAX_PLIES
    );
    let (id, generation) = db.query_row(
        "INSERT INTO opening_priority(target,reply_epoch,game_line,game_prefix,game_generation)
         VALUES(?1,?2,?3,?4,1)
         ON CONFLICT(target,reply_epoch,game_line,game_prefix)
           WHERE game_line IS NOT NULL AND state='preparing'
         DO UPDATE SET game_generation=game_generation+1,game_after=0 RETURNING id,game_generation",
        (target, epoch, &route.line, prefix),
        |r| Ok((r.get(0)?, r.get::<_, i64>(1)?)),
    )?;
    Ok((id, generation == 1))
}

struct GameDay<'a> {
    key: &'a str,
    due_head: Option<i64>,
    opening_paused: bool,
    authoring: i64,
}

#[derive(Clone, PartialEq, Eq)]
struct ScanBasis {
    day: String,
    head: i64,
    revision: i64,
    authoring: i64,
    selected: i64,
    checkpoint: Option<(i64, Option<i64>)>,
}

pub(super) struct ScanContinuation {
    basis: ScanBasis,
    after: i64,
    waiting_work: Option<i64>,
}

struct Prepared {
    basis: ScanBasis,
    entry: Option<Entry>,
    resume: Option<i64>,
    waiting_work: Option<i64>,
    checkpoint_changed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Recheck,
    NoOffer,
    Offered,
}

async fn capture(
    db: &Connection,
    day: &str,
    deadline: Instant,
    quantum: &Quantum,
) -> Result<Option<Prepared>> {
    let Some((head, revision, exhausted)) = db.query_row(
        "SELECT head,revision,complete AND cursor=size FROM study_order_state s
         WHERE singleton=1 AND day=?1 AND basis=revision AND head IS NOT NULL
           AND grouped_ready=1 AND authored_prefix_ready=1
           AND NOT EXISTS(SELECT 1 FROM study_order_entry WHERE generation=s.head AND ordinal=?2)",
        (day, GAME_ORDINAL),
        |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, bool>(2)?)),
    ).optional()? else {
        return Ok(None);
    };
    if !pending(db)? {
        return Ok(None);
    }
    let Some(day_state) = db.query_row(
        "SELECT d.due_head,s.paused,c.authoring FROM daily_day d
         CROSS JOIN new_opening_settings s CROSS JOIN daily_clock c WHERE d.day=?1 AND c.singleton=1",
        [day],
        |row| Ok(GameDay { key: day, due_head: row.get(0)?, opening_paused: row.get(1)?, authoring: row.get(2)? }),
    ).optional()? else {
        return Ok(None);
    };
    let scope = super::focus::scope(db, day)?;
    let selected = db.query_row("SELECT selected FROM queue_state WHERE singleton=1", [], |r| r.get(0))?;
    let checkpoint = db.query_row(
        "SELECT after_goal,waiting_work FROM study_order_game_scan WHERE singleton=1 AND day=?1",
        [day],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
    ).optional()?;
    let basis = ScanBasis { day: day.to_owned(), head, revision, authoring: day_state.authoring, selected, checkpoint };
    let (after, waiting) = quantum.game_scan.borrow().as_ref()
        .filter(|saved| saved.basis == basis)
        .map(|saved| (saved.after, saved.waiting_work))
        .or(checkpoint)
        .unwrap_or_default();
    let waiting = active_waiter(db, waiting)?;
    let mut remaining = CAPTURE_BYTES;
    let scan = Scan { waiting_work: waiting, ..Scan::default() };
    let scan = prepare(db, &day_state, scope.as_ref(), selected, &mut remaining, deadline, quantum, after, scan).await?;
    let entry = scan.ready.or_else(|| {
        (exhausted && scan.resume.is_none()).then(|| scan.waiting.map(|(entry, _)| entry)).flatten()
    });
    let next_checkpoint = scan.resume.or_else(|| scan.waiting_work.map(|_| 0))
        .map(|after| (after, scan.waiting_work));
    Ok(Some(Prepared {
        basis, entry, resume: scan.resume, waiting_work: scan.waiting_work,
        checkpoint_changed: checkpoint != next_checkpoint,
    }))
}

impl Prepared {
    fn needs_publish(&self) -> bool {
        self.entry.is_some() || self.checkpoint_changed
    }

    fn publish(&self, db: &Connection, day: &str) -> Result<bool> {
        let current: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM study_order_state s
             WHERE day=?1 AND head=?2 AND basis=?3 AND revision=?3
               AND NOT EXISTS(SELECT 1 FROM study_order_entry WHERE generation=s.head AND ordinal=?4))",
            (day, self.basis.head, self.basis.revision, GAME_ORDINAL),
            |r| r.get(0),
        )?;
        if !current {
            return Ok(false);
        }
        if self.checkpoint_changed {
            publish_scan(db, day, self.resume, self.waiting_work)?;
        }
        let Some(entry) = &self.entry else {
            return Ok(false);
        };
        order::insert_entry(db, self.basis.head, GAME_ORDINAL, entry)?;
        Ok(true)
    }
}

pub(super) async fn turn(
    path: &std::path::Path,
    writer: &crate::writer::Writer,
    stop: &tokio::sync::watch::Receiver<bool>,
    day: String,
    quantum: &Quantum,
) -> Result<Outcome> {
    let start = Instant::now();
    let deadline = start + TURN_BUDGET;
    let capture_deadline = start + CAPTURE_BUDGET;
    let db = super::capture_before(path, capture_deadline, Some(stop))?;
    quantum.limit_sql(&db, capture_deadline, Some(stop));
    let snapshot = db.unchecked_transaction()?;
    let prepared = capture(&snapshot, &day, capture_deadline, quantum).await?;
    snapshot.commit()?;
    ensure!(!*stop.borrow(), crate::writer::Unavailable);
    let Some(prepared) = prepared else {
        quantum.game_scan.replace(None);
        return Ok(Outcome::Recheck);
    };
    let no_offer = prepared.resume.is_none() && prepared.entry.is_none();
    if !prepared.needs_publish() {
        quantum.game_scan.replace(None);
        return Ok(if no_offer { Outcome::NoOffer } else { Outcome::Recheck });
    }
    // Only resume past rows already checked without an offer. A failed
    // offer publication leaves that candidate available on the next turn.
    let continuation = prepared.resume.filter(|&after| after > 0 && prepared.entry.is_none())
        .map(|after| ScanContinuation {
            basis: prepared.basis.clone(), after, waiting_work: prepared.waiting_work,
        });
    let publish = move |db: &mut Connection| {
        if super::day_at(chrono::Utc::now().timestamp())? != day {
            return Ok(false);
        }
        crate::writer::bounded_transaction(db, deadline.min(Instant::now() + WRITE_BUDGET), |tx| {
            prepared.publish(tx, &day)
        })
    };
    #[cfg(test)]
    let publish = super::tests::guard_scheduler_write(publish);
    match writer.optional_until(deadline, publish).await {
        Ok(offered) => {
            quantum.game_scan.replace(None);
            Ok(if offered {
                Outcome::Offered
            } else if no_offer {
                Outcome::NoOffer
            } else {
                Outcome::Recheck
            })
        }
        Err(error) => {
            if !*stop.borrow() && let Some(continuation) = continuation {
                quantum.game_scan.replace(Some(continuation));
            }
            Err(error)
        }
    }
}

#[cfg(test)]
pub(crate) fn prepare_test(db: &mut Connection, now: i64) -> Result<()> {
    let day = super::day_at(now)?;
    let prepared = crate::daily_plan::complete_inline(capture(
        db, &day, Instant::now() + CAPTURE_BUDGET, &Quantum::default(),
    ))?;
    if let Some(prepared) = prepared.filter(Prepared::needs_publish) {
        let tx = db.transaction()?;
        prepared.publish(&tx, &day)?;
        tx.commit()?;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Work {
    goal: i64,
    generation: i64,
}

struct Goal {
    id: i64,
    target: String,
    epoch: i64,
    generation: i64,
    route: MissRoute,
}

#[derive(Default)]
struct Scan {
    pub ready: Option<Entry>,
    pub waiting: Option<(Entry, i64)>,
    pub resume: Option<i64>,
    pub waiting_work: Option<i64>,
}

async fn prepare(
    db: &Connection,
    day: &GameDay<'_>,
    scope: Option<&Scope>,
    selected: i64,
    remaining: &mut usize,
    deadline: Instant,
    quantum: &Quantum,
    after: i64,
    mut scan: Scan,
) -> Result<Scan> {
    let mut goals = db.prepare_cached(
        "SELECT id,target,reply_epoch,game_generation,game_prefix
         FROM opening_game_goals WHERE id>?1 AND game_after<=?2
         ORDER BY id LIMIT ?3",
    )?;
    let mut page = goals.query((after, selected, PAGE + 1))?;
    let mut checked = after;
    let mut count = 0;
    loop {
        let row = match page.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(error) => {
                let error = anyhow::Error::from(error);
                if super::interrupted(&error) {
                    scan.resume = Some(checked);
                    break;
                }
                return Err(error);
            }
        };
        quantum.checkpoint().await;
        if count == PAGE || Instant::now() >= deadline {
            scan.resume = Some(checked);
            break;
        }
        let id = row.get(0)?;
        let goal = match read_goal(row, remaining) {
            Ok(goal) => goal,
            Err(error) if error.is::<Preparing>() => {
                scan.resume = Some(checked);
                break;
            }
            Err(error) => return Err(error),
        };
        if let Some(goal) = goal {
            match goal
                .offer(db, day, scope, remaining, deadline, quantum)
                .await
            {
                Ok(Some(Offer::Ready(entry))) => {
                    scan.ready = Some(entry);
                    break;
                }
                Ok(Some(Offer::AfterLease(work))) => scan.waiting_work = Some(work),
                Ok(None) => {}
                Err(error) if error.is::<catalog::RouteUnavailable>() || error.is::<PrefixDeferred>() => {}
                // This goal was tried. The bounded scan can continue after
                // it now and will revisit it when the checkpoint wraps.
                Err(error) if resumable(&error) => {}
                Err(error) => return Err(error),
            }
        }
        checked = id;
        count += 1;
    }
    if scan.resume.is_none() {
        // Prove ready Game work before checking the one separately yielded
        // goal. A timeout on that goal cannot discard a ready offer.
        let waiting: Result<Option<(Offer, i64)>> = async {
            let mut stmt = db.prepare_cached(
                "SELECT id,target,reply_epoch,game_generation,game_prefix,game_after
                 FROM opening_game_goals WHERE game_after>0 AND game_after>?1
                 ORDER BY game_after,id LIMIT 1",
            )?;
            let mut rows = stmt.query([selected])?;
            let Some(row) = rows.next()? else {
                return Ok(None);
            };
            let available_after = row.get(5)?;
            let Some(goal) = read_goal(row, remaining)? else {
                return Ok(None);
            };
            let entry = goal
                .offer(db, day, scope, remaining, deadline, quantum)
                .await?;
            Ok(entry.map(|entry| (entry, available_after)))
        }
        .await;
        match waiting {
            Ok(Some((Offer::Ready(waiting), after))) => {
                if scan
                    .ready
                    .as_ref()
                    .is_none_or(|ready| ready.card != waiting.card)
                {
                    scan.waiting = Some((waiting, after));
                }
            }
            Ok(Some((Offer::AfterLease(work), _))) => scan.waiting_work = Some(work),
            Ok(None) => {}
            Err(error) if error.is::<catalog::RouteUnavailable>() || error.is::<PrefixDeferred>() => {}
            Err(error) if resumable(&error) => scan.resume = Some(0),
            Err(error) => return Err(error),
        }
    }
    Ok(scan)
}

#[derive(Debug)]
struct PrefixDeferred;

impl std::fmt::Display for PrefixDeferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The exact opening prefix needs more preparation")
    }
}

impl std::error::Error for PrefixDeferred {}

// A lane can revisit later goals while retaining the exact Catalog cursor
// for a long proof. Retain only facts from the same authoring revision.
#[derive(Default)]
pub(super) struct PrefixCache(RefCell<BTreeMap<i64, CachedPrefix>>);

struct CachedPrefix {
    authoring: i64,
    touched: Instant,
    progress: PrefixProgress,
}

#[derive(Default)]
struct PrefixProgress {
    settled: BTreeMap<usize, bool>,
    pending: Option<(usize, catalog::PrefixWitness)>,
}

impl PrefixCache {
    fn take(&self, goal: i64, authoring: i64) -> PrefixProgress {
        let mut cached = self.0.borrow_mut();
        cached.retain(|_, value| value.authoring == authoring && value.touched.elapsed() < Duration::from_secs(600));
        cached.remove(&goal).map_or_else(PrefixProgress::default, |value| value.progress)
    }

    fn retain(&self, goal: i64, authoring: i64, progress: PrefixProgress) {
        if progress.pending.is_none() {
            return;
        }
        let mut cached = self.0.borrow_mut();
        if cached.len() < 32 {
            cached.insert(goal, CachedPrefix { authoring, touched: Instant::now(), progress });
        }
    }
}

pub(super) fn resumable(error: &anyhow::Error) -> bool {
    error.is::<Preparing>()
        || error.is::<daily_reads::RouteReadBudgetExceeded>()
        || super::interrupted(error)
}

pub(super) fn pending(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_game_goals WHERE id>0)",
        [],
        |r| r.get(0),
    )?)
}

#[cfg(test)]
thread_local! {
    pub(super) static PREFIX_TEST_PAGES: std::cell::Cell<usize> = const { std::cell::Cell::new(16) };
    pub(crate) static EXPIRE_GOAL: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

fn read_goal(row: &rusqlite::Row<'_>, remaining: &mut usize) -> Result<Option<Goal>> {
    let prefix = row.get_ref(4)?.as_str()?;
    *remaining = remaining.checked_sub(prefix.len()).ok_or(Preparing)?;
    let Ok(route) = serde_json::from_str::<MissRoute>(prefix) else {
        return Ok(None);
    };
    if route.moves.is_empty() || route.moves.len() > chess::MAX_PLIES {
        return Ok(None);
    }
    Ok(Some(Goal {
        id: row.get(0)?,
        target: row.get(1)?,
        epoch: row.get(2)?,
        generation: row.get(3)?,
        route,
    }))
}

fn active_waiter(db: &Connection, waiting: Option<i64>) -> Result<Option<i64>> {
    if let Some(work) = waiting
        && !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM queue_issued WHERE work=?1)",
            [work],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(None);
    }
    Ok(waiting)
}

fn publish_scan(
    db: &Connection,
    day: &str,
    after: Option<i64>,
    waiting_work: Option<i64>,
) -> Result<()> {
    // Release can race publication without incrementing selection count.
    let waiting = active_waiter(db, waiting_work)?;
    if after.is_some() || waiting.is_some() {
        db.execute(
            "INSERT INTO study_order_game_scan(singleton,day,after_goal,waiting_work) VALUES(1,?1,?2,?3)
             ON CONFLICT(singleton) DO UPDATE SET
                day=excluded.day,after_goal=excluded.after_goal,
                waiting_work=excluded.waiting_work",
            (day, after.unwrap_or(0), waiting),
        )?;
    } else {
        db.execute("DELETE FROM study_order_game_scan WHERE singleton=1", [])?;
    }
    Ok(())
}

enum Offer {
    Ready(Entry),
    AfterLease(i64),
}

struct PublishedRoute {
    target: catalog::MissTarget,
    line: String,
    start_at: usize,
    version: String,
    route: chess::Route,
    board: pgn_reader::shakmaty::Chess,
}

impl Goal {
    fn published_route(
        &self,
        db: &Connection,
        scope: Option<&Scope>,
        remaining: &mut usize,
    ) -> Result<Option<PublishedRoute>> {
        let Some(target) = catalog::active_miss_target(db, &self.target)? else {
            return Ok(None);
        };
        if opening_catalog::reply_epoch(db, &self.target)? != Some(self.epoch)
            || scope.is_some_and(|scope| {
                scope.repertoire != target.repertoire_id || scope.color != target.color
                    || scope.line.as_ref().is_some_and(|line| *line != self.route.line)
            })
        {
            return Ok(None);
        }
        let lines = daily_reads::study_routes(
            db,
            &self.target,
            &target.repertoire_id,
            &target.color,
            Some(&self.route.line),
            "",
            1,
            remaining,
        )?;
        ensure!(!lines.budget_exhausted, Preparing);
        let Some(line) = lines.routes.into_iter().next() else {
            return Ok(None);
        };
        let Some(raw) = line.route.as_ref() else {
            return Ok(None);
        };
        let Ok(route) = serde_json::from_str::<chess::Route>(raw) else {
            return Ok(None);
        };
        let Ok(board) = chess::position(&route.fen) else {
            return Ok(None);
        };
        if chess::position_id(&board) != self.route.root
            || !route.moves.starts_with(&self.route.moves)
        {
            return Ok(None);
        }
        Ok(Some(PublishedRoute {
            target, version: chess::id(&[raw]), line: line.line,
            start_at: line.start_at, route, board,
        }))
    }

    async fn authorized_reply(
        &self,
        db: &Connection,
        authored: &PublishedRoute,
        position: &str,
        ply: usize,
        movement: &str,
        remaining: &mut usize,
        progress: &mut PrefixProgress,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<String>> {
        let target = &authored.target;
        let Some(card) = daily_reads::route_reply(
            db, &target.repertoire_id, &target.color, position, movement, remaining,
        )? else {
            return Ok(None);
        };
        if ply >= authored.start_at {
            return Ok(Some(card));
        }
        if let Some(authorized) = progress.settled.get(&ply) {
            return Ok(authorized.then_some(card));
        }
        let mut witness = match progress.pending.take() {
            Some((pending_ply, witness)) if pending_ply == ply => witness,
            _ => catalog::PrefixWitness::new(
                &target.repertoire_id, &target.color, &authored.route.fen, &authored.route.moves[..=ply],
            )?.ok_or(Preparing)?,
        };
        // A prefix proof has its own slice so an expensive route cannot
        // consume the entire Game turn or hide later routes.
        let deadline = Instant::now() + Duration::from_millis(50);
        let pages = std::cell::Cell::new(0);
        #[cfg(test)]
        let page_limit = PREFIX_TEST_PAGES.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let page_limit = 16;
        let proof = witness.resume(db, &async || {
            let visited = pages.get();
            pages.set(visited + 1);
            visited >= page_limit || Instant::now() >= deadline || stopped().await
        }).await;
        match proof {
            Ok(Some(authorized)) => {
                progress.settled.insert(ply, authorized);
                Ok(authorized.then_some(card))
            }
            Ok(None) => {
                progress.pending = Some((ply, witness));
                Err(PrefixDeferred.into())
            }
            Err(error) if super::interrupted(&error) => {
                progress.pending = Some((ply, witness));
                Err(PrefixDeferred.into())
            }
            Err(error) => Err(error),
        }
    }

    async fn offer(
        self,
        db: &Connection,
        day: &GameDay<'_>,
        scope: Option<&Scope>,
        remaining: &mut usize,
        deadline: Instant,
        quantum: &Quantum,
    ) -> Result<Option<Offer>> {
        let mut progress = quantum.game_prefixes.take(self.id, day.authoring);
        let offered = self.offer_with_prefix(db, day, scope, remaining, deadline, quantum, &mut progress).await;
        if offered.is_err() {
            quantum.game_prefixes.retain(self.id, day.authoring, progress);
        }
        offered
    }

    async fn offer_with_prefix(
        &self,
        db: &Connection,
        day: &GameDay<'_>,
        scope: Option<&Scope>,
        remaining: &mut usize,
        deadline: Instant,
        quantum: &Quantum,
        progress: &mut PrefixProgress,
    ) -> Result<Option<Offer>> {
        #[cfg(test)]
        ensure!(!EXPIRE_GOAL.with(|goal| goal.get() == self.id), Preparing);
        let Some(authored) =
            self.published_route(db, scope, remaining)?
        else {
            return Ok(None);
        };
        // The same exact route gate applies to ordinary and Game offers.
        // Leave the durable goal pending and let this scan try the next goal.
        if crate::opening_retry::route_is_paused(db, &authored.line, &authored.version)? {
            return Ok(None);
        }
        let target = &authored.target;
        let mut board = authored.board.clone();
        let focus = if scope.is_some() {
            super::focus::active_request(db, day.key)?
        } else {
            None
        };
        let stopped = async || {
            quantum.checkpoint().await;
            Instant::now() >= deadline
        };
        let last = self.route.moves.len() - 1;
        let mut members = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut fallback = None;
        let mut group_deadline = deadline;
        let grouped: Result<Option<Offer>> = async {
            for (ply, movement) in self.route.moves.iter().enumerate() {
                quantum.checkpoint().await;
                ensure!(Instant::now() < group_deadline, Preparing);
                if chess::color_name(board.turn()) == target.color {
                    let position = chess::position_id(&board);
                    let terminal = ply == last;
                    let reply = self.authorized_reply(
                        db, &authored, &position, ply, movement, remaining, progress, &stopped,
                    ).await?;
                    if let Some(card) = reply {
                        if terminal && card != self.target {
                            return Ok(None);
                        }
                        let work = Work {
                            goal: self.id,
                            generation: self.generation,
                        };
                        if let Some(candidate) = candidate(db, day, &card, ply, terminal, work)? {
                            match candidate {
                                Candidate::Held => break,
                                Candidate::AfterLease(work) if members.is_empty() => {
                                    return Ok(Some(Offer::AfterLease(work)));
                                }
                                Candidate::AfterLease(_) => break,
                                Candidate::Ready(member) => {
                                    if member.introduction && day.opening_paused {
                                        break;
                                    }
                                    if !daily_reads::issued_position_available(
                                        db, &card, &position, &target.color,
                                    )? {
                                        break;
                                    }
                                    if seen.insert(card) {
                                        members.push(member);
                                        if members.len() == 1 {
                                            fallback = compile_offer(db, &authored, members.clone(), focus.clone(), remaining, deadline, quantum).await?;
                                            if fallback.is_none() {
                                                return Ok(None);
                                            }
                                            group_deadline = deadline.min(Instant::now() + Duration::from_millis(150));
                                        }
                                    }
                                    if members.len() == study_content::MAX_TARGETS {
                                        break;
                                    }
                                }
                            }
                        }
                    } else if terminal {
                        return Ok(None);
                    }
                }
                let Ok(movement) = chess::parse_move(&board, movement) else {
                    return Ok(None);
                };
                board.play_unchecked(movement);
            }
            if members.len() < 2 {
                return Ok(None);
            }
            Ok(compile_offer(db, &authored, members, focus, remaining, group_deadline, quantum)
                .await?.map(Offer::Ready))
        }.await;
        match grouped {
            Ok(Some(offer)) => Ok(Some(offer)),
            Ok(None) => Ok(fallback.map(Offer::Ready)),
            Err(error) if fallback.is_some() && (resumable(&error)
                || error.is::<PrefixDeferred>() || error.is::<catalog::RouteUnavailable>()) => {
                Ok(fallback.map(Offer::Ready))
            }
            Err(error) => Err(error),
        }
    }
}

async fn compile_offer(
    db: &Connection, authored: &PublishedRoute, members: Vec<Member>, focus: Option<String>,
    remaining: &mut usize, deadline: Instant, quantum: &Quantum,
) -> Result<Option<Entry>> {
    let Some(first) = members.first() else {
        return Ok(None);
    };
    let mut route = authored.route.clone();
    let target = &authored.target;
    route.moves.truncate(members.last().expect("nonempty pass").ply + 1);
    let prepared = match study_content::prepare(
        db, &target.repertoire_id, &target.color, &route, remaining, async || {
            quantum.checkpoint().await;
            ensure!(Instant::now() < deadline, Preparing);
            Ok(())
        },
    ).await {
        Ok(prepared) if members.iter().all(|member| prepared.contains(member.ply, &member.card)) => prepared,
        Ok(_) => return Ok(None),
        Err(error) if error.is::<catalog::RouteUnavailable>() => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut entry = Entry {
        card: first.card.clone(),
        kind: "opening".into(),
        availability: first.availability,
        schedule: first.schedule,
        affects_kind_order: false,
        balance: None,
        pending_after: first.pending_after,
        pending_accepted_at: first.pending_accepted_at,
        obligation: first.obligation,
        opening_retry: None,
        generation: 0,
        ordinal: 0,
        opening_pass: None,
        opening_prepared: None,
        opening_singleton: None,
    };
    let payload = Payload {
        pass: Pass {
            line: authored.line.clone(),
            version: authored.version.clone(),
            route,
            balances: vec![None; members.len()],
            members,
            prepared_digest: None,
            focus,
            exhausted_focus_repeat: false,
        },
        prepared,
    };
    let (plan, prepared) = payload.encode()?;
    *remaining = remaining.checked_sub(plan.len()).ok_or(Preparing)?;
    entry.opening_pass = Some(plan);
    entry.opening_prepared = Some(prepared);
    Ok(Some(entry))
}

enum Candidate {
    Held,
    AfterLease(i64),
    Ready(Member),
}

fn candidate(
    db: &Connection,
    day: &GameDay<'_>,
    card: &str,
    ply: usize,
    terminal: bool,
    work: Work,
) -> Result<Option<Candidate>> {
    Ok(db.query_row(
        "SELECT p.availability_version,p.schedule_version,p.due_at IS NULL,
                EXISTS(SELECT 1 FROM daily_due d WHERE d.day=?1 AND d.generation=?2
                     AND d.card_id=p.card_id AND d.schedule_version=p.schedule_version),
                EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id
                     AND (h.until_day IS NULL OR h.until_day>?1)),
                (SELECT i.work FROM queue_issued i WHERE i.card_id=p.card_id),
                EXISTS(SELECT 1 FROM study_order_route_defer r WHERE
                    (r.day,r.card,r.availability,r.schedule,r.authoring)=
                    (?1,p.card_id,p.availability_version,p.schedule_version,(SELECT authoring FROM daily_clock)))
         FROM prepared_queue p
         WHERE p.card_id=?3 AND p.active=1 AND p.kind='opening'",
        (day.key, day.due_head, card),
        |r| {
            let introduction: bool = r.get(2)?;
            let review_slot: bool = r.get(3)?;
            let held: bool = r.get(4)?;
            if r.get::<_, bool>(6)? || held && (introduction || terminal) {
                return Ok(Some(Candidate::Held));
            }
            if !terminal && !introduction && (!review_slot || held) {
                return Ok(None);
            }
            if let Some(lease) = r.get::<_, Option<i64>>(5)? {
                return Ok(Some(Candidate::AfterLease(lease)));
            }
            Ok(Some(Candidate::Ready(Member {
                ply,
                card: card.to_owned(),
                availability: r.get(0)?,
                schedule: r.get(1)?,
                pending_after: None,
                pending_accepted_at: None,
                obligation: None,
                opening_retry: None,
                introduction,
                review_slot,
                game: Some(work),
            })))
        },
    ).optional()?.unwrap_or(Some(Candidate::Held)))
}

pub(crate) fn current(db: &Connection, day: &str, member: &Member, work: &Work) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM opening_priority g CROSS JOIN prepared_queue p ON p.card_id=?3
           CROSS JOIN new_opening_settings s
           WHERE g.id=?1 AND g.game_generation=?2 AND g.state='preparing'
             AND p.active=1 AND p.availability_version=?4 AND p.schedule_version=?5
             AND (NOT s.paused OR NOT ?7) AND NOT EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id
               AND (h.until_day IS NULL OR h.until_day>?6)))",
        params![work.goal, work.generation, member.card, member.availability, member.schedule, day, member.introduction],
        |r| r.get(0),
    )?)
}

/// A retained, prepared Game pass can continue across its own accepted
/// effects. Higher-priority immediate work and a changed focus end that pass.
pub(crate) fn continuation_current(
    db: &Connection, day: &str, plan: &Pass, work: &Work,
) -> Result<bool> {
    if super::focus::active_request(db, day)? != plan.focus {
        return Ok(false);
    }
    if !plan.members.iter().all(|member| member.game.as_ref() == Some(work)) {
        return Ok(false);
    }
    Ok(!db.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_pending INDEXED BY queue_pending_order
           WHERE available_after<=?1)",
        [crate::queue_store::GAME_PUZZLE_MISS_PRIORITY],
        |row| row.get::<_, bool>(0),
    )?)
}

pub(crate) fn reserve(db: &Connection, lease: i64, member: &Member, work: &Work) -> Result<()> {
    db.execute(
        "INSERT INTO opening_game_lease VALUES(1,?1,?2,?3,?4)
         ON CONFLICT(singleton) DO UPDATE SET work=excluded.work,goal=excluded.goal,
             generation=excluded.generation,introduction=excluded.introduction",
        (lease, work.goal, work.generation, member.introduction),
    )?;
    Ok(())
}

/// Settle only the generation in this lease. A newer miss can arrive while
/// the same target is open in Study and keeps a separate obligation.
pub(crate) fn finish(db: &Connection, lease: i64, card: &str, completed: bool) -> Result<bool> {
    let Some((goal, generation, introduction)) = db.query_row(
        "SELECT goal,generation,introduction FROM opening_game_lease WHERE singleton=1 AND work=?1",
        [lease], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?)),
    ).optional()? else { return Ok(false) };
    if completed {
        db.execute(
            "UPDATE opening_priority SET state='fulfilled' WHERE id=?1 AND game_generation=?2
             AND state='preparing' AND target=?3",
            (goal, generation, card),
        )?;
        // A free introduction may remove an uncommitted regular candidate.
        // Refill the regular lane against its unchanged charged allowance.
        if introduction {
            db.execute(
                "UPDATE daily_clock SET openings=openings+1 WHERE current_day IS NOT NULL",
                [],
            )?;
        }
    } else {
        db.execute(
            "UPDATE opening_priority SET game_after=(SELECT selected+1 FROM queue_state WHERE singleton=1)
             WHERE id=?1 AND game_generation=?2 AND state='preparing'",
            (goal, generation),
        )?;
    }
    db.execute(
        "DELETE FROM opening_game_lease WHERE singleton=1 AND work=?1",
        [lease],
    )?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{daily_store, db::Database, queue_store, review, study::Next};
    use anyhow::Context;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::{Value, json};

    #[test]
    fn game_opening_pass_prepares_reviews_and_introductions_before_study() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut db = Database::init(&directory.path().join("spanish-pass.sqlite3"))?;
        let now = chrono::Utc::now().timestamp();
        db.execute("UPDATE new_opening_settings SET opening_limit=0,tactic_limit=0", [])?;
        let route = chess::parse_gap_pgn(
            "1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4 Nf6 5. O-O Nxe4 6. d4 b5 7. Bb3 d5 8. dxe5 Be6 9. c3 *",
        )?.main;
        let line = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Open Spanish".into(), color: "white".into(), route: route.clone(), start_at: 0,
        }, None)?;
        db.execute(
            "INSERT INTO learning SELECT id,5,3,?1,
               CASE WHEN answers=json_array('e2e4') THEN ?2 ELSE ?1 END
             FROM active_cards WHERE json_extract(answers,'$[0]') IN ('e2e4','g1f3','f1b5','b5a4','e1g1')",
            (now - 172_800, now + 172_800),
        )?;
        let target: String = db.query_row(
            "SELECT id FROM active_cards WHERE answers=json_array('c2c3')", [], |row| row.get(0),
        )?;
        let epoch = opening_catalog::reply_epoch(&db, &target)?.context("current target epoch")?;
        let (goal, _) = accept(&db, &target, epoch, &MissRoute {
            line, root: chess::position_id(&chess::position(&route.fen)?), moves: route.moves,
        })?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_test_day(&mut db, now)?;
        let day = daily_store::day_at(now)?;
        let entry = order::head(&db, &day)?.context("prepared Game pass")?;
        let pass: Pass = serde_json::from_str(entry.opening_pass.as_deref().context("prepared members")?)?;
        assert_eq!(pass.members.iter().map(|member| member.ply).collect::<Vec<_>>(),
            [2, 4, 6, 8, 10, 12, 14, 16]);
        // The consumer may check the issued route/version and exact goal
        // generation, but must never rediscover the goal's route or members.
        db.flush_prepared_statement_cache();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read { table_name: "opening_game_goals", .. }
            | AuthAction::Read { table_name: "opening_priority", column_name: "game_prefix" }
            | AuthAction::Read { table_name: "opening_catalog_line", column_name: "drill_path" | "drill_root" } => Authorization::Deny,
            _ => Authorization::Allow,
        }));
        let mut view = serde_json::to_value(review::next_at(&mut db, Next {
            after: None, dataset: None,
        }, now)?.context("issued Spanish pass")?)?;
        let run = view["opening"]["run"].clone();
        let dataset = crate::db::dataset(&db)?;
        let command = |db: &mut Connection, view: &Value, action: Value| -> Result<Value> {
            Ok(review::opening_command_at(db, serde_json::from_value(json!({
                "dataset":dataset, "run":view["opening"]["run"], "revision":view["opening"]["revision"],
                "action":action,
            }))?, now)?["view"].clone())
        };
        // First recall or replay of the contextual e4.
        view = if view["opening"]["role"] == "recall" {
            command(&mut db, &view, json!({"kind":"play","movement":"e2e4"}))?
        } else {
            command(&mut db, &view, json!({"kind":"replay"}))?
        };
        view = command(&mut db, &view, json!({"kind":"advance"}))?;
        for (index, movement) in ["g1f3","f1b5","b5a4","e1g1","d2d4","a4b3","d4e5","c2c3"].into_iter().enumerate() {
            assert_eq!(view["opening"]["run"], run);
            view = command(&mut db, &view, json!({"kind":"play","movement":movement}))?;
            assert_eq!(view["opening"]["feedback"]["rating"], "Good");
            if index != 7 {
                view = command(&mut db, &view, json!({"kind":"advance"}))?;
            }
        }
        db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        assert_eq!(db.query_row("SELECT state FROM opening_priority WHERE id=?1", [goal], |row| row.get::<_, String>(0))?, "fulfilled");
        assert_eq!(db.query_row("SELECT count(*) FROM attempts WHERE result IS NOT NULL", [], |row| row.get::<_, i64>(0))?, 8);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn paused_earlier_game_route_leaves_later_goal_issuable() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("paused-game-route.sqlite3");
        let mut db = Database::init(&path)?;
        let now = chrono::Utc::now().timestamp();
        db.execute(
            "UPDATE new_opening_settings SET opening_limit=0,ordering='standard'",
            [],
        )?;
        let line =
            |db: &Connection, name: &str, pgn: &str| -> Result<(String, String, MissRoute)> {
                let route = chess::parse_gap_pgn(pgn)?.main;
                let id = catalog::save_opening(
                    db,
                    &catalog::OpeningInput {
                        name: name.to_owned(),
                        color: "white".to_owned(),
                        route: route.clone(),
                        start_at: 0,
                    },
                    None,
                )?;
                let card = db.query_row(
                    "SELECT id FROM active_cards WHERE answers=json_array(?1)",
                    [route.moves.last().context("authored move")?],
                    |row| row.get(0),
                )?;
                let root = chess::position_id(&chess::position(&route.fen)?);
                Ok((
                    id.clone(),
                    card,
                    MissRoute {
                        line: id,
                        root,
                        moves: route.moves,
                    },
                ))
            };
        let (interrupted_line, early, early_route) = line(&db, "Interrupted route", "1. e4 *")?;
        let (_, later, later_route) = line(&db, "Independent route", "1. d4 *")?;
        db.execute(
            "INSERT INTO learning VALUES(?1,5,3,?2,?2)",
            (&early, now - 172_800),
        )?;
        while !queue_store::seed_batch(&mut db)? {}
        daily_store::prepare_required_test_day(&mut db, now)?;
        let next = |db: &mut Connection| {
            review::next_at(
                db,
                Next {
                    after: None,
                    dataset: None,
                },
                now,
            )
        };
        let first = serde_json::to_value(next(&mut db)?.context("initial opening review")?)?;
        let dataset = crate::db::dataset(&db)?;
        let command = |db: &mut Connection, view: &Value, action: Value| -> Result<Value> {
            review::opening_command_at(
                db,
                serde_json::from_value(json!({
                    "dataset": dataset, "run": view["opening"]["run"],
                    "revision": view["opening"]["revision"], "action": action,
                }))?,
                now,
            )
        };
        let missed = command(&mut db, &first, json!({"kind":"play","movement":"d2d4"}))?;
        assert_eq!(missed["view"]["opening"]["feedback"]["rating"], "Again");
        let correction = command(&mut db, &missed["view"], json!({
            "kind": "play", "movement": missed["view"]["opening"]["guide"],
        }))?;
        command(&mut db, &correction["view"], json!({"kind":"leave"}))?;
        let gate: String =
            db.query_row("SELECT line FROM opening_route_miss", [], |row| row.get(0))?;
        assert_eq!(gate, interrupted_line);

        let goal = |card: &str, route: &MissRoute| -> Result<i64> {
            let epoch = opening_catalog::reply_epoch(&db, card)?.context("current reply epoch")?;
            Ok(accept(&db, card, epoch, route)?.0)
        };
        let first_goal = goal(&early, &early_route)?;
        let second_goal = goal(&later, &later_route)?;
        assert!(first_goal < second_goal);
        daily_store::prepare_required_test_day(&mut db, now)?;

        let writer = crate::writer::Writer::start(Database::open(&path)?, None)?;
        let offered = daily_store::tests::guarded_game_offer_turn(&path, &writer, now).await;
        writer.close();
        assert!(offered?);
        let ready = serde_json::to_value(next(&mut db)?.context("independent later Game goal")?)?;
        assert_eq!(ready["opening"]["guide"], "d2d4");
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM opening_game_goals WHERE id IN (?1,?2)",
                (first_goal, second_goal),
                |row| row.get::<_, i64>(0)
            )?,
            2,
            "publication and issuance leave both goals durable until accepted"
        );
        Ok(())
    }
}
