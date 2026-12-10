//! Queue's durable obligations for verified Game opening departures.
use super::{
    Day, Preparing, Quantum,
    focus::Scope,
    opening_pass::{Member, Pass},
    order::Entry,
};
use crate::{
    catalog, chess,
    opening_catalog::{self, MissRoute, daily_reads},
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::time::Instant;

const PAGE: usize = 12;
const MAX_PREFIX_BYTES: usize = 16 * 1024;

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
         DO UPDATE SET game_generation=game_generation+1 RETURNING id,game_generation",
        (target, epoch, &route.line, prefix),
        |r| Ok((r.get(0)?, r.get::<_, i64>(1)?)),
    )?;
    invalidate_order(db)?;
    Ok((id, generation == 1))
}

fn invalidate_order(db: &Connection) -> Result<()> {
    db.execute(
        "UPDATE study_order_state SET basis=NULL,revision=revision+1 WHERE singleton=1",
        [],
    )?;
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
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

pub(super) enum Scan {
    Ready(Entry),
    More(i64),
    Settled,
}

pub(super) async fn prepare(
    db: &Connection,
    day: &Day,
    scope: Option<&Scope>,
    remaining: &mut usize,
    deadline: Instant,
    quantum: &Quantum,
) -> Result<Scan> {
    let after: i64 = db.query_row(
        "SELECT coalesce((SELECT after_goal FROM study_order_game_scan
             WHERE singleton=1 AND day=?1 AND revision=(SELECT revision FROM study_order_state)),0)",
        [&day.key],
        |r| r.get(0),
    )?;
    let mut goals = db.prepare_cached(
        "SELECT id,target,reply_epoch,game_generation,game_prefix
         FROM opening_priority INDEXED BY opening_game_priority_sequence
         WHERE game_line IS NOT NULL AND state='preparing' AND id>?1
         ORDER BY id LIMIT ?2",
    )?;
    let mut page = goals.query((after, PAGE + 1))?;
    let mut checked = after;
    let mut count = 0;
    while let Some(row) = page.next()? {
        quantum.checkpoint().await;
        if count == PAGE || Instant::now() >= deadline {
            return Ok(Scan::More(checked));
        }
        let id = row.get(0)?;
        let prefix = row.get_ref(4)?.as_str()?;
        *remaining = remaining.checked_sub(prefix.len()).ok_or(Preparing)?;
        let goal = Goal {
            id,
            target: row.get(1)?,
            epoch: row.get(2)?,
            generation: row.get(3)?,
            route: serde_json::from_str(prefix)?,
        };
        match goal
            .offer(db, day, scope, remaining, deadline, quantum)
            .await
        {
            Ok(Some(entry)) => return Ok(Scan::Ready(entry)),
            Ok(None) => {}
            Err(error) if error.is::<catalog::RouteUnavailable>() => {}
            Err(error) if error.is::<Preparing>() || super::interrupted(&error) => {
                return Ok(Scan::More(checked));
            }
            Err(error) => return Err(error),
        }
        checked = id;
        count += 1;
    }
    Ok(Scan::Settled)
}

pub(super) fn publish_scan(db: &Connection, day: &str, after: Option<i64>) -> Result<()> {
    if let Some(after) = after {
        db.execute(
            "INSERT INTO study_order_game_scan SELECT 1,?1,revision,?2 FROM study_order_state
             WHERE singleton=1 ON CONFLICT(singleton) DO UPDATE SET
                day=excluded.day,revision=excluded.revision,after_goal=excluded.after_goal",
            (day, after),
        )?;
    } else {
        db.execute("DELETE FROM study_order_game_scan WHERE singleton=1", [])?;
    }
    Ok(())
}

impl Goal {
    async fn offer(
        self,
        db: &Connection,
        day: &Day,
        scope: Option<&Scope>,
        remaining: &mut usize,
        deadline: Instant,
        quantum: &Quantum,
    ) -> Result<Option<Entry>> {
        let Some(target) = catalog::active_miss_target(db, &self.target)? else {
            return Ok(None);
        };
        if opening_catalog::reply_epoch(db, &self.target)? != Some(self.epoch)
            || scope.is_some_and(|scope| {
                scope.repertoire != target.repertoire_id
                    || scope.color != target.color
                    || scope
                        .line
                        .as_ref()
                        .is_some_and(|line| *line != self.route.line)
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
            remaining,
        )?;
        let Some(line) = lines.routes.into_iter().next() else {
            return Ok(None);
        };
        let Some(raw) = line.route else {
            return Ok(None);
        };
        let mut route: chess::Route = serde_json::from_str(&raw)?;
        let mut board = chess::position(&route.fen)?;
        if chess::position_id(&board) != self.route.root
            || !route.moves.starts_with(&self.route.moves)
        {
            return Ok(None);
        }
        let focus = if scope.is_some() {
            super::focus::active_request(db, &day.key)?
        } else {
            None
        };
        let last = self.route.moves.len() - 1;
        for (ply, movement) in self.route.moves.iter().enumerate() {
            quantum.checkpoint().await;
            ensure!(Instant::now() < deadline, Preparing);
            if chess::color_name(board.turn()) == target.color {
                let position = chess::position_id(&board);
                let terminal = ply == last;
                let reply = daily_reads::route_reply(
                    db,
                    &target.repertoire_id,
                    &target.color,
                    &position,
                    movement,
                    remaining,
                )?;
                if let Some(card) = reply {
                    let authorized = ply >= line.start_at
                        || catalog::published_authorizes_prefix(
                            db,
                            &target.repertoire_id,
                            &target.color,
                            &route.fen,
                            &route.moves[..=ply],
                        )?;
                    if terminal && (card != self.target || !authorized) {
                        return Ok(None);
                    }
                    if authorized {
                        let work = Work {
                            goal: self.id,
                            generation: self.generation,
                        };
                        if let Some(candidate) = candidate(db, day, &card, ply, terminal, work)? {
                            match candidate {
                                Candidate::Held => return Ok(None),
                                Candidate::Ready(member) => {
                                    if member.introduction && day.opening_paused {
                                        return Ok(None);
                                    }
                                    if !daily_reads::issued_position_available(
                                        db,
                                        &card,
                                        &position,
                                        &target.color,
                                    )? {
                                        return Ok(None);
                                    }
                                    route.moves.truncate(ply + 1);
                                    let entry = Entry {
                                        card: member.card.clone(),
                                        kind: "opening".into(),
                                        availability: member.availability,
                                        schedule: member.schedule,
                                        affects_kind_order: false,
                                        balance: None,
                                        pending_after: member.pending_after,
                                        pending_accepted_at: member.pending_accepted_at,
                                        obligation: member.obligation,
                                        generation: 0,
                                        ordinal: 0,
                                        opening_pass: Some(serde_json::to_string(&Pass {
                                            line: line.line,
                                            version: chess::id(&[&raw]),
                                            route,
                                            members: vec![member],
                                            balances: vec![None],
                                            focus,
                                            exhausted_focus_repeat: false,
                                            ordered: true,
                                        })?),
                                    };
                                    let bytes = entry.opening_pass.as_ref().map_or(0, String::len);
                                    *remaining = remaining.checked_sub(bytes).ok_or(Preparing)?;
                                    return Ok(Some(entry));
                                }
                            }
                        }
                    }
                } else if terminal {
                    return Ok(None);
                }
            }
            let movement = chess::parse_move(&board, movement)?;
            board.play_unchecked(movement);
        }
        Ok(None)
    }
}

enum Candidate {
    Held,
    Ready(Member),
}

fn candidate(
    db: &Connection,
    day: &Day,
    card: &str,
    ply: usize,
    terminal: bool,
    work: Work,
) -> Result<Option<Candidate>> {
    Ok(db.query_row(
        "SELECT p.availability_version,p.schedule_version,p.due_at IS NULL,q.available_after,q.accepted_at,q.obligation,
                EXISTS(SELECT 1 FROM daily_due d WHERE d.day=?1 AND d.generation=?2
                     AND d.card_id=p.card_id AND d.schedule_version=p.schedule_version),
                EXISTS(SELECT 1 FROM study_card_holds h WHERE h.card=p.card_id
                     AND (h.until_day IS NULL OR h.until_day>?1)),
                EXISTS(SELECT 1 FROM queue_issued i WHERE i.card_id=p.card_id)
                OR EXISTS(SELECT 1 FROM study_order_route_defer r WHERE
                    (r.day,r.card,r.availability,r.schedule,r.authoring)=
                    (?1,p.card_id,p.availability_version,p.schedule_version,(SELECT authoring FROM daily_clock)))
         FROM prepared_queue p LEFT JOIN queue_pending q ON q.card_id=p.card_id AND q.availability=p.availability_version
         WHERE p.card_id=?3 AND p.active=1 AND p.kind='opening'",
        (&day.key, day.due_head, card),
        |r| {
            let introduction: bool = r.get(2)?;
            let review_slot: bool = r.get(6)?;
            let held: bool = r.get(7)?;
            if r.get::<_, bool>(8)? || held && (introduction || terminal) {
                return Ok(Some(Candidate::Held));
            }
            if !terminal && !introduction && (!review_slot || held) {
                return Ok(None);
            }
            Ok(Some(Candidate::Ready(Member {
                ply,
                card: card.to_owned(),
                availability: r.get(0)?,
                schedule: r.get(1)?,
                pending_after: r.get(3)?,
                pending_accepted_at: r.get(4)?,
                obligation: r.get(5)?,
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

pub(crate) fn reserve(db: &Connection, lease: i64, member: &Member, work: &Work) -> Result<()> {
    db.execute(
        "UPDATE queue_issued SET game_goal=?2,game_generation=?3,game_restore_pending=?4,
         game_introduction=?5 WHERE work=?1",
        (
            lease,
            work.goal,
            work.generation,
            member.pending_after.is_some(),
            member.introduction,
        ),
    )?;
    Ok(())
}

/// Settle only the generation in this lease. A newer miss can arrive while
/// the same target is open in Study and keeps a separate obligation.
pub(crate) fn finish(
    db: &Connection,
    goal: i64,
    generation: i64,
    card: &str,
    introduction: bool,
    completed: bool,
) -> Result<()> {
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
    }
    invalidate_order(db)
}
