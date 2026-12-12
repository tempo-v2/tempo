//! Queue's optional count of unfinished Game corrections in general Study.
use super::{Goal, PAGE, PrefixDeferred, PrefixProgress, Preparing, Quantum, catalog, chess, daily_reads, read_goal, resumable};
use anyhow::{Result, ensure};
use chrono::Utc;
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    path::Path,
    time::{Duration, Instant},
};
use tokio::sync::watch::Receiver;

const GOALS: usize = 256;
const REPLY_ADDRESSES: usize = 4096;
const BYTES: usize = 1024 * 1024;
const WITNESS_BYTES: usize = 65536;
const TURN: Duration = Duration::from_millis(500);
const WRITE: Duration = Duration::from_millis(25);
const CAPTURE: Duration = TURN.saturating_sub(WRITE.saturating_mul(2));
const RETRY_SECONDS: i64 = 60;
const DEFERRED: &str = "null";

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Availability {
    Exact { count: usize },
    Limited { at_least: usize },
    Updating,
    Unavailable,
}

#[derive(Serialize)]
pub(crate) struct Summary {
    dataset: String,
    day: String,
    #[serde(flatten)]
    pub(crate) availability: Availability,
}

#[derive(Deserialize, Serialize)]
struct ReplyAddress {
    card: String,
    position_available: bool,
}

fn authoring(db: &Connection) -> Result<i64> {
    Ok(db.prepare_cached("SELECT authoring FROM daily_clock WHERE singleton=1")?.query_row([], |row| row.get(0))?)
}

pub(crate) fn read(db: &Connection, now: i64) -> Result<Summary> {
    let day = super::super::day_at(now)?;
    let dataset = crate::db::dataset(db)?;
    let paused = db.query_row("SELECT paused FROM new_opening_settings", [], |row| row.get(0))?;
    let mut goals = db.prepare(
        "SELECT g.id,g.target,EXISTS(
            SELECT 1 FROM opening_game_lease l CROSS JOIN queue_issued q ON q.work=l.work
            WHERE l.singleton=1 AND l.goal=g.id AND l.generation=g.game_generation)
         FROM opening_priority g INDEXED BY opening_game_priority_sequence
         WHERE g.game_line IS NOT NULL AND g.state='preparing' AND g.id>0
         ORDER BY g.id LIMIT ?1",
    )?;
    let mut rows = goals.query([GOALS + 1])?;
    let revision = authoring(db)?;
    let mut witness = db.prepare(
        "SELECT replies IS NULL,
                CASE WHEN octet_length(replies)<=?3 THEN replies END
         FROM opening_correction_route WHERE goal=?1 AND authoring=?2",
    )?;
    let mut reply_state = db.prepare(
        "SELECT p.active, p.due_at IS NULL, EXISTS(
            SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id
            AND (h.until_day IS NULL OR h.until_day>?2))
         FROM prepared_queue p WHERE p.card_id=?1 AND p.kind='opening'",
    )?;
    let mut count = 0;
    let mut inspected = 0;
    let mut remaining_addresses = REPLY_ADDRESSES;
    let mut remaining_bytes = BYTES;
    let mut updating = false;
    let mut limited = false;
    while let Some(row) = rows.next()? {
        if inspected == GOALS {
            limited = true;
            break;
        }
        inspected += 1;
        // A matching active lease is already issued. Authoring evidence is
        // only required to decide whether an unissued goal can be selected.
        if row.get::<_, bool>(2)? {
            count += 1;
            continue;
        }
        let goal: i64 = row.get(0)?;
        let fact = witness.query_row((goal, revision, remaining_bytes), |r| {
            Ok((r.get::<_, bool>(0)?, r.get::<_, Option<String>>(1)?))
        }).optional()?;
        let Some((invalid, raw)) = fact else {
            updating = true;
            continue;
        };
        if invalid {
            continue;
        }
        let Some(raw) = raw else {
            limited = true;
            break;
        };
        remaining_bytes -= raw.len();
        let Some(replies): Option<Vec<ReplyAddress>> = serde_json::from_str(&raw)? else {
            limited = true;
            continue;
        };
        let target = row.get_ref(1)?.as_str()?;
        ensure!(replies.last().is_some_and(|reply| reply.card == target) && replies.len() <= chess::MAX_PLIES / 2 + 1);
        let Some(left) = remaining_addresses.checked_sub(replies.len()) else {
            limited = true;
            break;
        };
        remaining_addresses = left;
        if available(&mut reply_state, &day, paused, &replies)? {
            count += 1;
        }
    }
    let availability = if updating {
        Availability::Updating
    } else if !limited {
        Availability::Exact { count }
    } else if count > 0 {
        Availability::Limited { at_least: count }
    } else {
        Availability::Unavailable
    };
    Ok(Summary { dataset, day, availability })
}

fn available(
    reply_state: &mut rusqlite::Statement<'_>,
    day: &str,
    paused: bool,
    replies: &[ReplyAddress],
) -> Result<bool> {
    let terminal = replies.len() - 1;
    for (index, reply) in replies.iter().enumerate() {
        let state = reply_state
            .query_row((&reply.card, day), |row| {
                Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?, row.get::<_, bool>(2)?))
            })
            .optional()?;
        let Some((true, unseen, held)) = state else {
            return Ok(false);
        };
        if (unseen || index == terminal) && (held || !reply.position_available) || unseen && paused {
            return Ok(false);
        }
    }
    Ok(true)
}

#[derive(Clone, Copy, Default)]
pub(in crate::daily_store) struct Cursor {
    authoring: Option<i64>,
    after: i64,
    reclaim_after: i64,
    retry_at: i64,
    more: bool,
}

impl Cursor {
    pub(in crate::daily_store) fn retry_delay(self, now: i64) -> Duration {
        if self.more || self.reclaim_after != 0 {
            Duration::ZERO
        } else {
            Duration::from_secs(self.retry_at.saturating_sub(now).clamp(0, RETRY_SECONDS) as u64)
        }
    }
}

struct Page {
    cursor: Cursor,
    routes: Vec<(i64, Option<String>)>,
    reclaim: Vec<i64>,
    now: i64,
}

impl Page {
    fn capture_reclaim(&mut self, db: &Connection) -> Result<()> {
        let mut scan = db.prepare(
            "SELECT r.goal, NOT EXISTS(
                 SELECT 1 FROM opening_priority g WHERE g.id=r.goal
                 AND g.game_line IS NOT NULL AND g.state='preparing')
             FROM opening_correction_route r WHERE r.goal>?1 ORDER BY r.goal LIMIT ?2",
        )?;
        let mut rows = scan.query((self.cursor.reclaim_after, PAGE))?;
        let mut after = 0;
        let mut checked = 0;
        while let Some(row) = rows.next()? {
            after = row.get(0)?;
            checked += 1;
            if row.get(1)? {
                self.reclaim.push(after);
            }
        }
        self.cursor.reclaim_after = if checked == PAGE { after } else { 0 };
        Ok(())
    }

    fn publish(&self, db: &Connection) -> Result<bool> {
        if self.cursor.authoring != Some(authoring(db)?) {
            return Ok(false);
        }
        let mut put = db.prepare_cached(
            "INSERT OR REPLACE INTO opening_correction_route(goal,authoring,replies,retry_after)
             SELECT ?1,?2,?3,?4 WHERE EXISTS(
                 SELECT 1 FROM opening_priority WHERE id=?1 AND game_line IS NOT NULL AND state='preparing')",
        )?;
        for (goal, replies) in &self.routes {
            let retry_after = if replies.as_deref() == Some(DEFERRED) { self.now + RETRY_SECONDS } else { 0 };
            put.execute((goal, self.cursor.authoring, replies, retry_after))?;
        }
        let mut delete = db.prepare_cached(
            "DELETE FROM opening_correction_route WHERE goal=?1 AND NOT EXISTS(
                 SELECT 1 FROM opening_priority WHERE id=?1 AND game_line IS NOT NULL AND state='preparing')",
        )?;
        for goal in &self.reclaim {
            delete.execute([goal])?;
        }
        Ok(true)
    }
}

async fn capture(
    db: &Connection,
    mut cursor: Cursor,
    deadline: Instant,
    stop: Option<&Receiver<bool>>,
    quantum: &Quantum,
) -> Result<Page> {
    let now = Utc::now().timestamp();
    let revision = authoring(db)?;
    if cursor.authoring != Some(revision) {
        cursor.authoring = Some(revision);
        cursor.after = 0;
        cursor.retry_at = now + RETRY_SECONDS;
    }
    let mut page = Page { cursor, routes: Vec::new(), reclaim: Vec::new(), now };
    page.cursor.more = true;
    page.capture_reclaim(db)?;
    let mut goals = db.prepare(
        "SELECT g.id,g.target,g.reply_epoch,g.game_generation,
                CASE WHEN r.goal IS NULL THEN g.game_prefix END,r.goal IS NOT NULL
         FROM opening_priority g INDEXED BY opening_game_priority_sequence
         LEFT JOIN opening_correction_route r
           ON r.goal=g.id AND r.authoring=?1 AND (r.retry_after=0 OR r.retry_after>?4)
         WHERE g.game_line IS NOT NULL AND g.state='preparing' AND g.id>?2
         ORDER BY g.id LIMIT ?3",
    )?;
    let mut rows = goals.query((revision, cursor.after, PAGE, now))?;
    let mut remaining = BYTES;
    let mut checked = 0;
    loop {
        quantum.checkpoint().await;
        ensure!(!stop.is_some_and(|stop| *stop.borrow()), crate::writer::Unavailable);
        if Instant::now() >= deadline {
            break;
        }
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => {
                // Retry deferred proofs at the end of a traversal. New goals
                // later in the index always get their turn before a restart.
                page.cursor.more = checked == PAGE || now >= cursor.retry_at;
                if now >= cursor.retry_at && checked < PAGE {
                    page.cursor.after = 0;
                    page.cursor.retry_at = now + RETRY_SECONDS;
                }
                break;
            }
            Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) => break,
            Err(error) => return Err(error.into()),
        };
        let id = row.get(0)?;
        checked += 1;
        if !row.get::<_, bool>(5)? {
            let facts = async {
                let Some(goal) = read_goal(row, &mut remaining)? else {
                    return Ok(None);
                };
                let mut progress = quantum.correction_prefixes.take(goal.id, revision);
                let proof = route_replies(db, &goal, &mut remaining, deadline, quantum, &mut progress).await;
                if proof.is_err() {
                    quantum.correction_prefixes.retain(goal.id, revision, progress);
                }
                proof
            };
            let facts = facts.await;
            ensure!(!stop.is_some_and(|stop| *stop.borrow()), crate::writer::Unavailable);
            let replies = match facts {
                Ok(replies) => replies,
                Err(error) if error.is::<catalog::RouteUnavailable>() => None,
                Err(error) if error.is::<PrefixDeferred>() || resumable(&error) => Some(DEFERRED.to_owned()),
                Err(error) => return Err(error),
            };
            page.routes.push((id, replies));
        }
        page.cursor.after = id;
    }
    Ok(page)
}

async fn route_replies(
    db: &Connection,
    goal: &Goal,
    remaining: &mut usize,
    deadline: Instant,
    quantum: &Quantum,
    progress: &mut PrefixProgress,
) -> Result<Option<String>> {
    #[cfg(test)]
    ensure!(!super::EXPIRE_GOAL.with(|expired| expired.get() == goal.id), Preparing);
    let Some(authored) = goal.published_route(db, None, remaining)? else {
        return Ok(None);
    };
    let color = &authored.target.color;
    let mut board = authored.board.clone();
    let mut replies = Vec::new();
    let stopped = async || {
        quantum.checkpoint().await;
        Instant::now() >= deadline
    };
    for (ply, movement) in goal.route.moves.iter().enumerate() {
        quantum.checkpoint().await;
        ensure!(Instant::now() < deadline, Preparing);
        let terminal = ply + 1 == goal.route.moves.len();
        let learner = chess::color_name(board.turn()) == color;
        if terminal && !learner {
            return Ok(None);
        }
        if learner {
            let position = chess::position_id(&board);
            let reply = goal.authorized_reply(
                db, &authored, &position, ply, movement, remaining, progress, &stopped,
            ).await?;
            if let Some(card) = reply {
                let position_available = daily_reads::issued_position_available(db, &card, &position, color)?;
                if terminal && (card != goal.target || !position_available) {
                    return Ok(None);
                }
                replies.push(ReplyAddress { card, position_available });
            } else if terminal {
                return Ok(None);
            }
        }
        let Ok(movement) = chess::parse_move(&board, movement) else {
            return Ok(None);
        };
        board.play_unchecked(movement);
    }
    let replies = serde_json::to_string(&replies)?;
    ensure!(replies.len() <= WITNESS_BYTES, Preparing);
    Ok(Some(replies))
}

pub(in crate::daily_store) async fn turn(
    path: &Path,
    writer: &crate::writer::Writer,
    stop: &Receiver<bool>,
    cursor: &Cell<Cursor>,
    quantum: &Quantum,
) -> Result<bool> {
    let start = Instant::now();
    let deadline = start + TURN;
    let capture_deadline = start + CAPTURE;
    let db = super::super::preparation_read(path, capture_deadline, Some(stop), quantum)?;
    let current = cursor.get();
    if !current.more && current.reclaim_after == 0
        && current.authoring == Some(authoring(&db)?)
        && Utc::now().timestamp() < current.retry_at
        && !db.prepare_cached(
            "SELECT 1 FROM opening_priority INDEXED BY opening_game_priority_sequence
             WHERE game_line IS NOT NULL AND state='preparing' AND id>?1 ORDER BY id LIMIT 1",
        )?.exists([current.after])?
    {
        return Ok(false);
    }
    let snapshot = db.unchecked_transaction()?;
    let page = capture(&snapshot, current, capture_deadline, Some(stop), quantum).await?;
    // Release the read snapshot before submitting optional publication.
    snapshot.commit()?;
    ensure!(!*stop.borrow(), crate::writer::Unavailable);
    let next = page.cursor;
    if page.routes.is_empty() && page.reclaim.is_empty() {
        cursor.set(next);
        return Ok(false);
    }
    let deferred_goal = page.routes.iter().any(|(_, replies)| replies.as_deref() == Some(DEFERRED));
    let publish = move |db: &mut Connection| {
        crate::writer::bounded_transaction(db, deadline.min(Instant::now() + WRITE), |tx| page.publish(tx))
    };
    #[cfg(test)]
    let publish = super::super::tests::guard_scheduler_write(publish);
    let published = writer.optional_until(deadline, publish).await;
    if matches!(&published, Ok(true)) {
        cursor.set(next);
    } else if deferred_goal && !*stop.borrow() {
        // Publication is optional. If admission fails, keep traversing past
        // the timed-out goal and retry missing evidence on the next sweep.
        cursor.set(Cursor { reclaim_after: cursor.get().reclaim_after, ..next });
    }
    published
}

#[cfg(test)]
pub(crate) fn prepare_test(db: &mut Connection) -> Result<()> {
    prepare_test_with(db, &Quantum::default())
}

#[cfg(test)]
pub(in crate::daily_store) fn prepare_test_with(db: &mut Connection, quantum: &Quantum) -> Result<()> {
    let page = crate::daily_plan::complete_inline(capture(
        db, Cursor::default(), Instant::now() + CAPTURE, None, quantum,
    ))?;
    let tx = db.transaction()?;
    ensure!(page.publish(&tx)?);
    tx.commit()?;
    Ok(())
}
