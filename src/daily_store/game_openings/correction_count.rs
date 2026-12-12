//! Queue's optional count of unfinished Game corrections in general Study.
use super::{Goal, PAGE, Preparing, Quantum, catalog, chess, daily_reads, read_goal, resumable};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;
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

fn authoring(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT authoring FROM daily_clock WHERE singleton=1", [], |row| row.get(0))?)
}

pub(crate) fn read(db: &Connection, now: i64) -> Result<Summary> {
    let day = super::super::day_at(now)?;
    let dataset = crate::db::dataset(db)?;
    let paused = db.query_row("SELECT paused FROM new_opening_settings", [], |row| row.get(0))?;
    let mut goals = db.prepare(
        "SELECT g.target,r.authoring,r.replies,EXISTS(
            SELECT 1 FROM opening_game_lease l CROSS JOIN queue_issued q ON q.work=l.work
            WHERE l.singleton=1 AND l.goal=g.id AND l.generation=g.game_generation)
         FROM opening_priority g INDEXED BY opening_game_priority_sequence
         LEFT JOIN opening_correction_route r ON r.goal=g.id AND r.authoring=?1
         WHERE g.game_line IS NOT NULL AND g.state='preparing' AND g.id>0
         ORDER BY g.id LIMIT ?2",
    )?;
    let mut rows = goals.query((authoring(db)?, GOALS + 1))?;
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
        if row.get::<_, Option<i64>>(1)?.is_none() {
            updating = true;
            continue;
        }
        let Some(raw) = row.get_ref(2)?.as_str_or_null()? else {
            continue;
        };
        let Some(left) = remaining_bytes.checked_sub(raw.len()) else {
            limited = true;
            break;
        };
        remaining_bytes = left;
        let replies: Vec<String> = serde_json::from_str(raw)?;
        let target = row.get_ref(0)?.as_str()?;
        ensure!(replies.last().is_some_and(|card| card == target) && replies.len() <= chess::MAX_PLIES / 2 + 1);
        let Some(left) = remaining_addresses.checked_sub(replies.len()) else {
            limited = true;
            break;
        };
        remaining_addresses = left;
        // The exact active Game lease already has work in progress. Other
        // leases and retry spacing can postpone a turn without removing it.
        if row.get::<_, bool>(3)? || available(&mut reply_state, &day, paused, &replies)? {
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
    replies: &[String],
) -> Result<bool> {
    let terminal = replies.len() - 1;
    for (index, card) in replies.iter().enumerate() {
        let state = reply_state
            .query_row((card, day), |row| {
                Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?, row.get::<_, bool>(2)?))
            })
            .optional()?;
        let Some((true, unseen, held)) = state else {
            return Ok(false);
        };
        if (unseen || index == terminal) && held || unseen && paused {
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
}

struct Page {
    cursor: Cursor,
    routes: Vec<(i64, Option<String>)>,
    reclaim: Vec<i64>,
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
            "INSERT OR REPLACE INTO opening_correction_route(goal,authoring,replies)
             SELECT ?1,?2,?3 WHERE EXISTS(
                 SELECT 1 FROM opening_priority WHERE id=?1 AND game_line IS NOT NULL AND state='preparing')",
        )?;
        for (goal, replies) in &self.routes {
            put.execute((goal, self.cursor.authoring, replies))?;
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

async fn capture(db: &Connection, mut cursor: Cursor, deadline: Instant, quantum: &Quantum) -> Result<Page> {
    let revision = authoring(db)?;
    if cursor.authoring != Some(revision) {
        cursor.authoring = Some(revision);
        cursor.after = 0;
    }
    let mut page = Page { cursor, routes: Vec::new(), reclaim: Vec::new() };
    page.capture_reclaim(db)?;
    let mut goals = db.prepare(
        "SELECT g.id,g.target,g.reply_epoch,g.game_generation,
                CASE WHEN r.goal IS NULL THEN g.game_prefix END,r.goal IS NOT NULL
         FROM opening_priority g INDEXED BY opening_game_priority_sequence
         LEFT JOIN opening_correction_route r ON r.goal=g.id AND r.authoring=?1
         WHERE g.game_line IS NOT NULL AND g.state='preparing' AND g.id>?2
         ORDER BY g.id LIMIT ?3",
    )?;
    let mut rows = goals.query((revision, cursor.after, PAGE))?;
    let mut remaining = BYTES;
    loop {
        quantum.checkpoint().await;
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(error) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) => break,
            Err(error) => return Err(error.into()),
        };
        if Instant::now() >= deadline {
            break;
        }
        let id = row.get(0)?;
        if !row.get::<_, bool>(5)? {
            let facts = async {
                let Some(goal) = read_goal(row, &mut remaining)? else {
                    return Ok(None);
                };
                route_replies(db, &goal, &mut remaining, deadline, quantum).await
            };
            let replies = match facts.await {
                Ok(replies) => replies,
                Err(error) if error.is::<catalog::RouteUnavailable>() => None,
                Err(error) if resumable(&error) => break,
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
) -> Result<Option<String>> {
    let Some(authored) = goal.published_route(db, None, remaining)? else {
        return Ok(None);
    };
    let color = &authored.target.color;
    let mut board = authored.board.clone();
    let mut replies = Vec::new();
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
            if let Some(card) = goal.authorized_reply(db, &authored, &position, ply, movement, remaining)? {
                if !daily_reads::issued_position_available(db, &card, &position, color)? {
                    return Ok(None);
                }
                replies.push(card);
            } else if terminal {
                return Ok(None);
            }
        }
        let Ok(movement) = chess::parse_move(&board, movement) else {
            return Ok(None);
        };
        board.play_unchecked(movement);
    }
    if replies.last() != Some(&goal.target) {
        return Ok(None);
    }
    let replies = serde_json::to_string(&replies)?;
    if replies.len() > WITNESS_BYTES {
        return Ok(None);
    }
    Ok(Some(replies))
}

pub(in crate::daily_store) async fn turn(
    path: &Path,
    writer: &crate::writer::Writer,
    stop: &Receiver<bool>,
    cursor: &Cell<Cursor>,
    quantum: &Quantum,
) -> Result<bool> {
    let deadline = Instant::now() + TURN;
    let db = super::super::capture_before(path, deadline, Some(stop))?;
    quantum.limit_sql(&db, deadline, Some(stop));
    let snapshot = db.unchecked_transaction()?;
    let page = capture(&snapshot, cursor.get(), deadline, quantum).await?;
    snapshot.commit()?;
    let next = page.cursor;
    if page.routes.is_empty() && page.reclaim.is_empty() {
        cursor.set(next);
        return Ok(false);
    }
    let publish = move |db: &mut Connection| {
        crate::writer::bounded_transaction(db, deadline.min(Instant::now() + WRITE), |tx| page.publish(tx))
    };
    #[cfg(test)]
    let publish = super::super::tests::guard_scheduler_write(publish);
    let published = writer.optional_until(deadline, publish).await?;
    if published {
        cursor.set(next);
    }
    Ok(published)
}

#[cfg(test)]
pub(crate) fn prepare_test(db: &mut Connection) -> Result<()> {
    let page = crate::daily_plan::complete_inline(capture(
        db, Cursor::default(), Instant::now() + TURN, &Quantum::default(),
    ))?;
    let tx = db.transaction()?;
    ensure!(page.publish(&tx)?);
    tx.commit()?;
    Ok(())
}
