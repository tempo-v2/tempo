//! Compile the published chess facts for a single addressed opening route.
//!
//! The caller owns the snapshot and captures no Learning or Study state here.
//! A prepared route describes every learner occurrence through its terminal
//! move. Target eligibility, first recall, and display remain consumer decisions.
use crate::{
    catalog::{MAX_PUBLISHED_ROUTE_BYTES, RouteUnavailable},
    chess,
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, types::ValueRef};
use serde::{Deserialize, Serialize};

use super::daily_reads::RouteReadBudgetExceeded;

pub(crate) const MAX_BYTES: usize = 1024 * 1024;
/// Number of scheduled reply addresses an issuance may validate.
pub(crate) const MAX_TARGETS: usize = 64;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Prepared {
    pub(crate) repertoire: String,
    pub(crate) color: String,
    pub(crate) arrival: Option<chess::Route>,
    pub(crate) steps: Vec<Step>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Step {
    pub(crate) ply: usize,
    pub(crate) fen: String,
    pub(crate) prefix: String,
    pub(crate) movement: String,
    pub(crate) opponent: Option<String>,
    pub(crate) reply: Option<Reply>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Reply {
    pub(crate) card: String,
    pub(crate) version: String,
    pub(crate) epoch: i64,
    pub(crate) position: String,
    pub(crate) answers: Vec<String>,
}

impl Prepared {
    pub(crate) fn contains(&self, ply: usize, card: &str) -> bool {
        self.step(ply).and_then(Step::authored_card) == Some(card)
    }

    pub(crate) fn authored_occurrences(&self) -> impl Iterator<Item = (usize, &str)> {
        self.steps
            .iter()
            .filter_map(|step| Some((step.ply, step.authored_card()?)))
    }

    pub(crate) fn step(&self, ply: usize) -> Option<&Step> {
        self.index(ply).map(|index| &self.steps[index])
    }

    pub(crate) fn retain_through(&mut self, ply: usize) -> Result<()> {
        let index = self.index(ply).ok_or(RouteUnavailable)?;
        self.steps.truncate(index + 1);
        self.steps[index].opponent = None;
        Ok(())
    }

    fn index(&self, ply: usize) -> Option<usize> {
        self.steps.binary_search_by_key(&ply, |step| step.ply).ok()
    }
}

impl Step {
    fn authored_card(&self) -> Option<&str> {
        let reply = self.reply.as_ref()?;
        reply
            .answers
            .contains(&self.movement)
            .then_some(reply.card.as_str())
    }
}

/// Check the published version by exact line address without reconstructing it.
pub(crate) fn current_line(db: &Connection, line: &str, version: &str) -> Result<bool> {
    let route = db
        .query_row(
            "SELECT CASE WHEN octet_length(o.canonical_route)<=?2 THEN o.canonical_route END
             FROM active_opening_route_identity i CROSS JOIN openings o ON o.id=i.id
             WHERE i.id=?1",
            (line, MAX_PUBLISHED_ROUTE_BYTES),
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(route.is_some_and(|route| chess::id(&[&route]) == version))
}

const MAX_REPERTOIRE_LABEL_BYTES: usize = 4096;

pub(crate) fn bounded_label(label: &str) -> Option<&str> {
    (label.len() <= MAX_REPERTOIRE_LABEL_BYTES && !label.trim().is_empty()).then_some(label)
}

pub(crate) fn decode_label(value: ValueRef<'_>) -> Option<String> {
    let ValueRef::Text(bytes) = value else {
        return None;
    };
    if bytes.len() > MAX_REPERTOIRE_LABEL_BYTES {
        return None;
    }
    bounded_label(std::str::from_utf8(bytes).ok()?).map(str::to_owned)
}

pub(crate) struct CurrentTarget {
    pub(crate) label: Option<String>,
}

/// Validate the exact published reply and its issued position. Study can
/// receive the label in the required lookup; Queue omits that projection.
pub(crate) fn current_target(
    db: &Connection, template: &Prepared, reply: &Reply, include_label: bool,
) -> Result<Option<CurrentTarget>> {
    let label = if include_label { "published.study_label" } else { "NULL" };
    let sql = format!(
        "SELECT CASE WHEN octet_length(c.fen)<=256 THEN c.fen END, {label}
         FROM active_cards c
         CROSS JOIN current_opening_catalog_reply published ON published.card=c.id
         WHERE c.id=?1 AND c.kind='opening' AND c.repertoire_id=?2 AND c.color=?3
           AND c.position_id=?4 AND c.answer_version=?5 AND published.epoch=?6"
    );
    let row = db.prepare_cached(&sql)?.query_row(
        (&reply.card, &template.repertoire, &template.color, &reply.position, &reply.version, reply.epoch),
        |row| Ok((row.get_ref(0)?.as_str().ok().map(str::to_owned), decode_label(row.get_ref(1)?))),
    ).optional()?;
    Ok(row.and_then(|(fen, label)| {
        let board = chess::position(fen.as_deref()?).ok()?;
        (chess::position_id(&board) == reply.position
            && chess::color_name(board.turn()) == template.color)
            .then_some(CurrentTarget { label })
    }))
}

fn charge(remaining: &mut usize, bytes: usize) -> Result<()> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or(RouteReadBudgetExceeded)?;
    Ok(())
}

/// The canonical route contains moves through a learner decision. Visit each
/// legal ply once and look up each learner reply by repertoire, side and exact
/// position. Limit both the template and the bytes consumed from the caller's
/// aggregate capture budget. `check` can yield and enforce the caller's deadline.
pub(crate) async fn prepare(
    db: &Connection,
    repertoire: &str,
    color: &str,
    route: &chess::Route,
    remaining: &mut usize,
    mut check: impl AsyncFnMut() -> Result<()>,
) -> Result<Prepared> {
    ensure!(
        (1..=chess::MAX_PLIES).contains(&route.moves.len()) && matches!(color, "white" | "black"),
        RouteUnavailable
    );
    let budget = (*remaining).min(MAX_BYTES);
    let mut available = budget;
    let result = async {
        charge(&mut available, 256 + 6 * (repertoire.len() + color.len()))?;
        let mut prepared = Prepared {
            repertoire: repertoire.to_owned(),
            color: color.to_owned(),
            arrival: None,
            steps: Vec::new(),
        };
        let mut board = chess::position(&route.fen).context(RouteUnavailable)?;
        let mut prefix = chess::opening_prefix_root(&board);
        let mut replies = db.prepare_cached(
            "SELECT c.id,c.answer_version,m.epoch,octet_length(c.answers),
                    CASE WHEN octet_length(c.answers)<=?4 THEN c.answers END
             FROM opening_catalog_head h CROSS JOIN opening_catalog_reply m
             ON (m.repertoire,m.color,m.generation)=(h.repertoire,h.color,h.generation)
             CROSS JOIN cards c ON c.id=m.card
             WHERE (h.repertoire,h.color)=(?1,?2) AND m.position=?3
               AND m.quarantined=0 AND m.repertoire<>'' AND c.kind='opening'",
        )?;
        for (ply, token) in route.moves.iter().enumerate() {
            check().await?;
            let movement = chess::parse_move(&board, token).context(RouteUnavailable)?;
            let uci = chess::uci(movement);
            ensure!(&uci == token, RouteUnavailable);
            if chess::color_name(board.turn()) == color {
                let fen = chess::fen(&board);
                let position = chess::position_id(&board);
                charge(
                    &mut available,
                    256 + fen.len() + position.len() + prefix.len() + uci.len(),
                )?;
                let answer_limit = available.min(MAX_PUBLISHED_ROUTE_BYTES);
                let mut rows = replies.query((repertoire, color, &position, answer_limit))?;
                let reply = if let Some(row) = rows.next()? {
                    let card = row.get_ref(0)?.as_str()?;
                    let version = row.get_ref(1)?.as_str()?;
                    ensure!(
                        row.get::<_, usize>(3)? <= MAX_PUBLISHED_ROUTE_BYTES,
                        RouteUnavailable
                    );
                    let answer_text = row
                        .get_ref(4)?
                        .as_str_or_null()?
                        .ok_or(RouteReadBudgetExceeded)?;
                    charge(
                        &mut available,
                        6 * (card.len() + version.len()) + answer_text.len(),
                    )?;
                    let answers = serde_json::from_str::<Vec<String>>(answer_text)
                        .context(RouteUnavailable)?;
                    charge(
                        &mut available,
                        answers.len() * std::mem::size_of::<String>(),
                    )?;
                    ensure!(!version.is_empty(), RouteUnavailable);
                    Some(Reply {
                        card: card.to_owned(),
                        version: version.to_owned(),
                        epoch: row.get(2)?,
                        position,
                        answers,
                    })
                } else {
                    None
                };
                drop(rows);
                if let Some(reply) = &reply {
                    for chunk in reply.answers.chunks(32) {
                        check().await?;
                        for answer in chunk {
                            let legal =
                                chess::parse_move(&board, answer).context(RouteUnavailable)?;
                            ensure!(chess::uci(legal) == *answer, RouteUnavailable);
                        }
                    }
                }
                prepared.steps.push(Step {
                    ply,
                    fen,
                    prefix: prefix.clone(),
                    movement: uci,
                    opponent: None,
                    reply,
                });
            } else if let Some(previous) = prepared.steps.last_mut() {
                ensure!(previous.opponent.is_none(), RouteUnavailable);
                previous.opponent = Some(uci);
            } else {
                ensure!(prepared.arrival.is_none(), RouteUnavailable);
                let fen = chess::fen(&board);
                charge(&mut available, fen.len() + uci.len())?;
                prepared.arrival = Some(chess::Route {
                    fen,
                    moves: vec![uci],
                });
            }
            prefix = chess::extend_opening_prefix(&prefix, token);
            board.play_unchecked(movement);
        }
        ensure!(
            prepared
                .steps
                .last()
                .is_some_and(|step| step.ply + 1 == route.moves.len()),
            RouteUnavailable
        );
        Ok(prepared)
    };
    let prepared = result.await;
    charge(remaining, budget - available)?;
    match prepared {
        Err(error) if budget == MAX_BYTES && error.is::<RouteReadBudgetExceeded>() => {
            Err(RouteUnavailable.into())
        }
        result => result,
    }
}

#[cfg(test)]
pub(crate) fn prepare_test(
    db: &Connection,
    repertoire: &str,
    color: &str,
    route: &chess::Route,
) -> Result<Prepared> {
    let mut remaining = MAX_BYTES;
    crate::daily_plan::complete_inline(prepare(
        db,
        repertoire,
        color,
        route,
        &mut remaining,
        async || Ok(()),
    ))
}
