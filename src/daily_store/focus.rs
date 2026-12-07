//! Explicit Study scope for today's prepared introduction order.
use super::{Preparing, charged, day, day_at};
use crate::{catalog, chess, db};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Scope {
    pub repertoire: String,
    pub color: String,
    pub line: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(crate) enum Command {
    Start {
        dataset: String,
        request: String,
        day: String,
        expected: i64,
        #[serde(flatten)]
        scope: Scope,
    },
    Stop {
        dataset: String,
        request: String,
    },
}

#[derive(Serialize)]
pub(crate) struct Delivery {
    request: String,
    active: bool,
}

#[derive(Serialize)]
pub(crate) struct Current {
    request: String,
    day: String,
    dataset: String,
    scope: Scope,
    remaining_slots: usize,
    paused: bool,
}

#[derive(Serialize)]
pub(crate) struct Status {
    day: String,
    revision: i64,
    focus: Option<Current>,
}

#[derive(Serialize)]
pub(crate) struct Availability {
    request: String,
    unseen: bool,
}

fn revision(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT coalesce((SELECT rowid*2+1-active FROM opening_study_focus
             ORDER BY rowid DESC LIMIT 1),0)",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn status(db: &Connection, now: i64) -> Result<Status> {
    Ok(Status {
        day: day_at(now)?,
        revision: revision(db)?,
        focus: current(db, now)?,
    })
}

fn validate_request(request: &str) -> Result<()> {
    ensure!(
        request.len() == 32 && request.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid opening study request"
    );
    Ok(())
}

pub(super) fn scope(db: &Connection, day: &str) -> Result<Option<Scope>> {
    Ok(db
        .query_row(
            "SELECT repertoire,color,line FROM opening_study_focus WHERE active=1 AND day=?1",
            [day],
            |row| {
                Ok(Scope {
                    repertoire: row.get(0)?,
                    color: row.get(1)?,
                    line: row.get(2)?,
                })
            },
        )
        .optional()?)
}

pub(super) fn active_request(db: &Connection, day: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT request FROM opening_study_focus WHERE active=1 AND day=?1",
            [day],
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn owns_request(db: &Connection, day: &str, request: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM opening_study_focus WHERE active=1 AND day=?1 AND request=?2)",
        (day, request),
        |row| row.get(0),
    )?)
}

pub(crate) fn current(db: &Connection, now: i64) -> Result<Option<Current>> {
    let key = day_at(now)?;
    let Some((request, scope)) = db.query_row(
        "SELECT request,repertoire,color,line FROM opening_study_focus WHERE active=1 AND day=?1",
        [&key],
        |row| Ok((row.get(0)?, Scope { repertoire: row.get(1)?, color: row.get(2)?, line: row.get(3)? })),
    ).optional()? else {
        return Ok(None);
    };
    let today = day(db, &key)?.ok_or(Preparing)?;
    Ok(Some(Current {
        request,
        day: key,
        dataset: db::dataset(db)?,
        scope,
        remaining_slots: today
            .opening_limit
            .saturating_sub(charged(db, &today, "opening")?),
        paused: today.opening_paused,
    }))
}

pub(crate) fn unseen(db: &Connection, now: i64) -> Result<Option<Availability>> {
    let Some(current) = current(db, now)? else {
        return Ok(None);
    };
    let scope = current.scope;
    let unseen = if scope.line.is_some() {
        let mut unseen = false;
        let mut learned =
            db.prepare_cached("SELECT EXISTS(SELECT 1 FROM learning WHERE card_id=?1)")?;
        for entry in scope.cards(db)?.into_iter().filter(|entry| entry.teachable) {
            if !learned.query_row([entry.card], |row| row.get::<_, bool>(0))? {
                unseen = true;
                break;
            }
        }
        unseen
    } else {
        ensure!(
            !catalog::published_scope_is_incomplete(db, &scope.repertoire, &scope.color)?,
            catalog::RouteUnavailable
        );
        db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM active_opening_position c WHERE (c.repertoire_id,c.color)=(?1,?2)
                  AND NOT EXISTS(SELECT 1 FROM learning WHERE card_id=c.id)
            )",
            (&scope.repertoire, &scope.color),
            |row| row.get(0),
        )?
    };
    Ok(Some(Availability {
        request: current.request,
        unseen,
    }))
}

pub(crate) fn apply(db: &mut Connection, command: Command, now: i64) -> Result<Delivery> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let day = day_at(now)?;
    let (request, active, changed) = match command {
        Command::Start {
            dataset,
            request,
            day: observed_day,
            expected,
            scope,
        } => {
            db::check_dataset(&tx, &dataset)?;
            validate_request(&request)?;
            ensure!(
                !scope.repertoire.is_empty()
                    && scope.repertoire.len() <= 128
                    && matches!(scope.color.as_str(), "white" | "black")
                    && scope
                        .line
                        .as_ref()
                        .is_none_or(|line| !line.is_empty() && line.len() <= 128),
                "Invalid opening study scope"
            );
            if let Some((saved, saved_day, active)) = tx.query_row(
                "SELECT repertoire,color,line,day,active FROM opening_study_focus WHERE request=?1",
                [&request],
                |row| Ok((Scope { repertoire: row.get(0)?, color: row.get(1)?, line: row.get(2)? },
                    row.get::<_, String>(3)?, row.get::<_, bool>(4)?)),
            ).optional()? {
                ensure!(saved == scope, "Opening study request already used");
                return Ok(Delivery { request, active: active && saved_day == day });
            }
            if observed_day != day || revision(&tx)? != expected {
                return Ok(Delivery {
                    request,
                    active: false,
                });
            }
            let additions_pending: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM study_add_new
                 WHERE day=?1 AND kind='opening' AND outcome IS NULL AND opening_focus IS NULL)",
                [&day],
                |row| row.get(0),
            )?;
            ensure!(!additions_pending, crate::writer::Unavailable);
            if let Some(line) = &scope.line {
                let available: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM active_opening_routes
                     WHERE (id,repertoire_id,color)=(?1,?2,?3) AND octet_length(route)<=?4)",
                    (
                        line,
                        &scope.repertoire,
                        &scope.color,
                        catalog::MAX_PUBLISHED_ROUTE_BYTES,
                    ),
                    |row| row.get(0),
                )?;
                ensure!(available, catalog::RouteUnavailable);
            } else {
                catalog::existing_repertoire(&tx, &scope.repertoire, &scope.color)?;
            }
            tx.execute("UPDATE opening_study_focus SET active=0 WHERE active=1", [])?;
            let changed = tx.execute(
                "INSERT INTO opening_study_focus VALUES(?1,?2,?3,?4,?5,1)",
                (&request, &day, &scope.repertoire, &scope.color, &scope.line),
            )?;
            (request, true, changed)
        }
        Command::Stop { dataset, request } => {
            db::check_dataset(&tx, &dataset)?;
            validate_request(&request)?;
            let changed = tx.execute(
                "UPDATE opening_study_focus SET active=0 WHERE request=?1 AND active=1 AND day=?2",
                (&request, &day),
            )?;
            (request, false, changed)
        }
    };
    if changed > 0 {
        // The active attempt owns its issued exercise. Only its unissued Queue
        // continuation was prepared for the former selection.
        tx.execute("DELETE FROM queue_opening_pass WHERE singleton=1", [])?;
        tx.execute(
            "UPDATE daily_clock SET openings=openings+1 WHERE singleton=1",
            [],
        )?;
    }
    tx.commit()?;
    Ok(Delivery { request, active })
}

pub(super) struct FocusCard {
    pub card: String,
    pub teachable: bool,
}

impl Scope {
    pub(super) fn cards(&self, db: &Connection) -> Result<Vec<FocusCard>> {
        crate::daily_plan::complete_inline(self.cards_resumable(db, &super::Quantum::default()))
    }

    pub(super) async fn cards_resumable(
        &self,
        db: &Connection,
        quantum: &super::Quantum,
    ) -> Result<Vec<FocusCard>> {
        if let Some(line) = &self.line {
            let content = db
                .query_row(
                    "SELECT CASE WHEN octet_length(route)<=?4 THEN route END,start_at
                 FROM active_opening_routes WHERE (id,repertoire_id,color)=(?1,?2,?3)",
                    (
                        line,
                        &self.repertoire,
                        &self.color,
                        catalog::MAX_PUBLISHED_ROUTE_BYTES,
                    ),
                    |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, usize>(1)?)),
                )
                .optional()?;
            let Some((route, start_at)) = content else {
                return Ok(Vec::new());
            };
            let route = route.ok_or(Preparing)?;
            let mut remaining = super::CAPTURE_BYTES - route.len();
            let route: chess::Route = serde_json::from_str(&route)?;
            let mut occurrences = HashMap::new();
            let mut complete = true;
            let mut reply = db.prepare_cached(
                "SELECT c.id,CASE WHEN octet_length(c.answers)<=?5 THEN
                    EXISTS(SELECT 1 FROM json_each(c.answers) WHERE value=?4) END,
                    octet_length(c.answers)
                 FROM active_opening_position c WHERE (c.repertoire_id,c.color,c.position_id)=(?1,?2,?3)",
            )?;
            ensure!(route.moves.len() <= chess::MAX_PLIES, "invalid route length");
            let mut board = chess::position(&route.fen)?;
            for (ply, token) in route.moves.iter().enumerate() {
                quantum.checkpoint().await;
                let movement = chess::parse_move(&board, token)?;
                if complete && chess::color_name(board.turn()) == self.color {
                    let current = reply
                        .query_row(
                            (
                                &self.repertoire,
                                &self.color,
                                chess::position_id(&board),
                                chess::uci(movement),
                                remaining.min(super::opening_pass::MAX_ANSWER_BYTES),
                            ),
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, Option<bool>>(1)?,
                                    row.get::<_, usize>(2)?,
                                ))
                            },
                        )
                        .optional()?;
                    let current = current
                        .map(|(card, matching, answer_bytes)| {
                            let matching = matching.ok_or(Preparing)?;
                            remaining = remaining
                                .checked_sub(answer_bytes + card.len())
                                .ok_or(Preparing)?;
                            Ok::<_, Preparing>((card, matching))
                        })
                        .transpose()?;
                    match current {
                        Some((card, true)) => {
                            let occurrence = occurrences.entry(card).or_insert((ply, false));
                            if !occurrence.1
                                && (ply >= start_at
                                    || catalog::published_authorizes_prefix(
                                        db, &self.repertoire, &self.color, &route.fen, &route.moves[..=ply],
                                    )?)
                            {
                                *occurrence = (ply, true);
                            }
                        }
                        Some((_, false)) => complete = false,
                        None => complete = ply < start_at,
                    }
                }
                board.play_unchecked(movement);
            }
            // Keep the first authorized occurrence in route order. A card with
            // no authorized occurrence keeps its first place as a prerequisite.
            let mut ordered: Vec<_> = occurrences.into_iter().collect();
            ordered.sort_unstable_by_key(|(_, (ply, _))| *ply);
            Ok(ordered
                .into_iter()
                .map(|(card, (_, teachable))| FocusCard { card, teachable })
                .collect())
        } else {
            let mut after = String::new();
            let mut result = Vec::new();
            let mut bytes = 0;
            loop {
                quantum.checkpoint().await;
                let page = crate::opening_catalog::daily_reads::scope_cards_after(
                    db, &self.repertoire, &self.color, &after,
                )?;
                if page.is_empty() {
                    break;
                }
                for (id, published) in page {
                    after = id.clone();
                    if !published {
                        continue;
                    }
                    bytes += id.len() + std::mem::size_of::<String>();
                    ensure!(
                        bytes <= super::CAPTURE_BYTES / 4,
                        "Opening study scope exceeds its budget"
                    );
                    result.push(FocusCard { card: id, teachable: true });
                }
            }
            Ok(result)
        }
    }
}
