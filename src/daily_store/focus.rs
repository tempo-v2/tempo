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

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Destination {
    Repertoire,
    Daily,
}

#[derive(Deserialize)]
pub(crate) struct Handoff {
    request: String,
    day: String,
    destination: Destination,
}

#[derive(Debug)]
pub(crate) struct SelectionChanged;

impl std::fmt::Display for SelectionChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The selection changed. Check again.")
    }
}
impl std::error::Error for SelectionChanged {}

impl Handoff {
    // Stop leaves the request in place. Compare the latest row even for
    // Daily so a newer Start followed by Stop cannot authorize an old Next.
    pub(crate) fn check(&self, tx: &rusqlite::Transaction<'_>, now: i64) -> Result<()> {
        let repertoire = matches!(self.destination, Destination::Repertoire);
        let matches = tx.query_row(
            "SELECT request=?1 AND day=?2 AND active=?3 AND (NOT ?3 OR line IS NULL)
             FROM opening_study_focus ORDER BY rowid DESC LIMIT 1",
            (&self.request, &self.day, repertoire),
            |row| row.get::<_, bool>(0),
        ).optional()?;
        ensure!(matches == Some(true) && self.day == day_at(now)?, SelectionChanged);
        Ok(())
    }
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
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    waiting_for_retry: bool,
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

pub(crate) fn active_request(db: &Connection, day: &str) -> Result<Option<String>> {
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

/// Browser-initiated Learn resolves one published line at a time using the
/// same introduction prerequisites as the active focus availability read.
pub(crate) fn line_has_unseen(
    db: &Connection,
    repertoire: &str,
    color: &str,
    line: &str,
) -> Result<bool> {
    has_unseen(db, &Scope {
        repertoire: repertoire.into(),
        color: color.into(),
        line: Some(line.into()),
    })
}

fn has_unseen(db: &Connection, scope: &Scope) -> Result<bool> {
    let mut learned = db.prepare_cached("SELECT EXISTS(SELECT 1 FROM learning WHERE card_id=?1)")?;
    for entry in scope.cards(db)?.into_iter().filter(|entry| entry.teachable) {
        if !learned.query_row([entry.card], |row| row.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn unseen(db: &Connection, now: i64) -> Result<Option<Availability>> {
    let Some(current) = current(db, now)? else {
        return Ok(None);
    };
    let scope = current.scope;
    let unseen = if scope.line.is_some() {
        has_unseen(db, &scope)?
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
    // Only the line status panel needs this fact. Route discovery and
    // exercise delivery remain independent of this optional read.
    let waiting_for_retry = match scope.line.as_deref() {
        Some(line) => crate::opening_retry::waiting_for_line(db, line)?,
        None => false,
    };
    Ok(Some(Availability {
        waiting_for_retry,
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
        let mut capture = self.capture(db, PrefixSearch::SinglePage)?;
        crate::daily_plan::complete_inline(capture.resume(db, self, &async || false))
            .map(|cards| cards.expect("interactive Focus does not yield"))
    }

    pub(super) async fn cards_resumable(
        &self,
        db: &Connection,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<Vec<FocusCard>>> {
        self.capture_cards(db)?.resume(db, self, stopped).await
    }

    pub(super) fn capture_cards(&self, db: &Connection) -> Result<CardsCapture> {
        self.capture(db, PrefixSearch::Resumable(None))
    }

    fn capture(&self, db: &Connection, prefix_search: PrefixSearch) -> Result<CardsCapture> {
        let Some(line) = &self.line else {
            return Ok(CardsCapture::Repertoire {
                after: String::new(), cards: Vec::new(), bytes: 0,
            });
        };
        let content = db.query_row(
            "SELECT CASE WHEN octet_length(route)<=?4 THEN route END,start_at
             FROM active_opening_routes WHERE (id,repertoire_id,color)=(?1,?2,?3)",
            (line, &self.repertoire, &self.color, catalog::MAX_PUBLISHED_ROUTE_BYTES),
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, usize>(1)?)),
        ).optional()?;
        let Some((route, start_at)) = content else {
            return Ok(CardsCapture::Empty);
        };
        let route = route.ok_or(Preparing)?;
        let remaining = super::CAPTURE_BYTES - route.len();
        let route: chess::Route = serde_json::from_str(&route)?;
        ensure!(route.moves.len() <= chess::MAX_PLIES, "invalid route length");
        let board = chess::position(&route.fen)?;
        Ok(CardsCapture::Exact(Box::new(ExactCards {
            route, start_at, remaining, board, ply: 0, complete: true,
            occurrences: HashMap::new(),
            prefix_search,
        })))
    }
}

pub(super) enum CardsCapture {
    Empty,
    Exact(Box<ExactCards>),
    Repertoire { after: String, cards: Vec<FocusCard>, bytes: usize },
}

pub(super) struct ExactCards {
    route: chess::Route,
    start_at: usize,
    remaining: usize,
    board: pgn_reader::shakmaty::Chess,
    ply: usize,
    complete: bool,
    occurrences: HashMap<String, (usize, bool)>,
    prefix_search: PrefixSearch,
}

enum PrefixSearch {
    SinglePage,
    Resumable(Option<catalog::PrefixWitness>),
}

impl PrefixSearch {
    async fn prove(
        &mut self,
        db: &Connection,
        scope: &Scope,
        root: &str,
        prefix: &[String],
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<bool>> {
        let Self::Resumable(pending) = self else {
            return catalog::published_authorizes_prefix(
                db, &scope.repertoire, &scope.color, root, prefix,
            ).map(Some);
        };
        if pending.is_none() {
            *pending = catalog::PrefixWitness::new(&scope.repertoire, &scope.color, root, prefix)?;
        }
        let Some(witness) = pending.as_mut() else {
            return Ok(Some(false));
        };
        let proved = witness.resume(db, stopped).await?;
        if proved.is_some() {
            *pending = None;
        }
        Ok(proved)
    }
}

impl CardsCapture {
    #[cfg(test)]
    pub(super) fn exact_ply(&self) -> Option<usize> {
        match self {
            Self::Exact(exact) => Some(exact.ply),
            _ => None,
        }
    }

    pub(super) async fn resume(
        &mut self,
        db: &Connection,
        scope: &Scope,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<Vec<FocusCard>>> {
        match self {
            Self::Empty => Ok(Some(Vec::new())),
            Self::Exact(exact) => exact.resume(db, scope, stopped).await,
            Self::Repertoire { after, cards, bytes } => {
                while !stopped().await {
                    let page = crate::opening_catalog::daily_reads::scope_cards_after(
                        db, &scope.repertoire, &scope.color, after,
                    )?;
                    if page.is_empty() {
                        return Ok(Some(std::mem::take(cards)));
                    }
                    for (id, published) in page {
                        after.clone_from(&id);
                        if published {
                            *bytes += id.len() + std::mem::size_of::<String>();
                            ensure!(*bytes <= super::CAPTURE_BYTES / 4, "Opening study scope exceeds its budget");
                            cards.push(FocusCard { card: id, teachable: true });
                        }
                    }
                }
                Ok(None)
            }
        }
    }
}

impl ExactCards {
    async fn resume(
        &mut self,
        db: &Connection,
        scope: &Scope,
        stopped: &impl AsyncFn() -> bool,
    ) -> Result<Option<Vec<FocusCard>>> {
        let mut reply = db.prepare_cached(
            "SELECT c.id,CASE WHEN octet_length(c.answers)<=?5 THEN
                EXISTS(SELECT 1 FROM json_each(c.answers) WHERE value=?4) END,
                octet_length(c.answers)
             FROM active_opening_position c WHERE (c.repertoire_id,c.color,c.position_id)=(?1,?2,?3)",
        )?;
        while let Some(token) = self.route.moves.get(self.ply) {
            if stopped().await {
                return Ok(None);
            }
            let movement = chess::parse_move(&self.board, token)?;
            if self.complete && chess::color_name(self.board.turn()) == scope.color {
                let current = reply.query_row(
                    (&scope.repertoire, &scope.color, chess::position_id(&self.board),
                        chess::uci(movement), self.remaining.min(super::opening_pass::MAX_ANSWER_BYTES)),
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<bool>>(1)?, row.get::<_, usize>(2)?)),
                ).optional()?;
                if let Some((card, matching, answer_bytes)) = current {
                    let matching = matching.ok_or(Preparing)?;
                    let remaining = self.remaining.checked_sub(answer_bytes + card.len()).ok_or(Preparing)?;
                    if matching {
                        let teachable = self.occurrences.get(&card).is_some_and(|(_, authorized)| *authorized);
                        let newly_authorized = if !teachable && self.ply < self.start_at {
                            let Some(proved) = self.prefix_search.prove(
                                db, scope, &self.route.fen, &self.route.moves[..=self.ply], stopped,
                            ).await? else {
                                return Ok(None);
                            };
                            proved
                        } else {
                            !teachable
                        };
                        let occurrence = self.occurrences.entry(card).or_insert((self.ply, false));
                        if newly_authorized {
                            *occurrence = (self.ply, true);
                        }
                    } else {
                        self.complete = false;
                    }
                    self.remaining = remaining;
                } else {
                    self.complete = self.ply < self.start_at;
                }
            }
            self.board.play_unchecked(movement);
            self.ply += 1;
        }
        // Keep the first authorized occurrence, or the first prerequisite.
        let mut ordered: Vec<_> = std::mem::take(&mut self.occurrences).into_iter().collect();
        ordered.sort_unstable_by_key(|(_, (ply, _))| *ply);
        Ok(Some(ordered.into_iter().map(|(card, (_, teachable))| FocusCard { card, teachable }).collect()))
    }
}
