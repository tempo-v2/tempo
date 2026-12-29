//! Replace one saved line. Authored routes and reply identities are immutable:
//! archive the old route and publish its replacement in the same transaction.
use crate::db::interactive::opening_authoring;
use crate::{
    catalog, chess, db, opening_catalog,
    opening_replacement::{self, EditRejected as Rejected},
    study_disclosure,
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
pub struct Locate {
    pub(crate) dataset: String,
    pub(crate) card: String,
    pub(crate) version: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Located {
    Unavailable,
    Editable {
        dataset: String,
        id: String,
        revision: i64,
        name: String,
        repertoire_id: String,
        color: String,
        route: chess::Route,
        start_at: usize,
        ply: usize,
    },
}

// This is an explicit authoring read. It has no access to Study's runs or attempts.
pub(crate) fn locate(tx: &Connection, input: Locate) -> Result<Located> {
    if input.dataset.len() > 64 || input.card.len() != 64 {
        return Ok(Located::Unavailable);
    }
    if db::dataset(tx)? != input.dataset {
        return Ok(Located::Unavailable);
    }
    let Some((position, repertoire, color, reply)) = tx
        .query_row(
            "SELECT position_id,repertoire_id,color,answer_version
             FROM active_cards WHERE id=?1 AND kind='opening'
               AND repertoire_id IS NOT NULL AND answer_version IS NOT NULL",
            [&input.card],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(Located::Unavailable);
    };
    if let Some(version) = input.version {
        let epoch: Option<i64> = tx
            .query_row(
                "SELECT epoch FROM current_opening_catalog_reply WHERE card=?1",
                [&input.card],
                |row| row.get(0),
            )
            .optional()?;
        if epoch.is_none_or(|epoch| crate::card_revision::opening_version(epoch, &reply) != version)
        {
            return Ok(Located::Unavailable);
        }
    }
    let Some(id) = tx
        .query_row(
            "SELECT live.id
             FROM (SELECT id FROM authored_openings WHERE repertoire_id=?2 AND color=?3
                   ORDER BY id LIMIT ?4) live
             CROSS JOIN opening_reply_line m ON m.card=?1 AND m.line=live.id
             ORDER BY live.id LIMIT 1",
            (
                &input.card,
                &repertoire,
                &color,
                catalog::MAX_PUBLISHED_ROUTE_SCAN,
            ),
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(Located::Unavailable);
    };
    let (name, route, start_at) = tx.query_row(
        "SELECT name,CASE WHEN octet_length(route)<=?2 THEN route END,start_at
         FROM authored_openings WHERE id=?1",
        (&id, catalog::MAX_PUBLISHED_ROUTE_BYTES),
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, usize>(2)?,
            ))
        },
    )?;
    let Some(route) = route else {
        return Ok(Located::Unavailable);
    };
    let route: chess::Route = serde_json::from_str(&route)?;
    ensure!(
        route.moves.len() <= chess::MAX_PLIES,
        "Invalid saved line length"
    );
    let mut board = chess::position(&route.fen)?;
    for (ply, movement) in route.moves.iter().enumerate() {
        let movement = chess::parse_move(&board, movement)?;
        if ply >= start_at
            && chess::color_name(board.turn()) == color
            && chess::position_id(&board) == position
            && chess::id(&["answer-v1", &chess::uci(movement)]) == reply
        {
            return Ok(Located::Editable {
                dataset: input.dataset,
                id,
                revision: opening_replacement::revision(tx, &repertoire)?,
                name,
                repertoire_id: repertoire,
                color,
                route,
                start_at,
                ply,
            });
        }
        board.play_unchecked(movement);
    }
    Ok(Located::Unavailable)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    dataset: String,
    line_id: String,
    revision: i64,
    moves: Vec<String>,
}

pub struct Prepared {
    dataset: String,
    command: String,
    line: String,
    repertoire: String,
    revision: i64,
    color: String,
    next: Option<catalog::OpeningPlan>,
    trim: bool,
    positions: Vec<String>,
    removed: BTreeSet<String>,
}

impl Prepared {
    pub(crate) fn repertoire_scope(&self) -> catalog::RepertoireScope {
        catalog::RepertoireScope {
            id: self.repertoire.clone(),
            color: self.color.clone(),
        }
    }
}

pub(crate) enum RouteEditDelivery {
    Prepared(Prepared),
    Replay(Value),
}

pub(crate) fn route_edit_receipt(mut receipt: Value, scope: catalog::RepertoireScope) -> Value {
    if let Some(fields) = receipt.as_object_mut() {
        fields.entry("kind").or_insert_with(|| "route_edited".into());
        fields.insert("repertoire".into(), serde_json::json!(scope));
    }
    receipt
}

impl Edit {
    fn command_id(&self, family: &str) -> Result<String> {
        Ok(chess::id(&[
            family,
            &self.dataset,
            &self.line_id,
            &self.revision.to_string(),
            &serde_json::to_string(&self.moves)?,
        ]))
    }

    pub fn replay_predecessor(&self, db: &Connection) -> Result<Value> {
        ensure!(db::dataset(db)? == self.dataset, Rejected::OtherDataset);
        opening_replacement::receipt(db, &self.command_id("saved-line-edit-v1")?)?
            .ok_or_else(|| Rejected::Superseded.into())
    }

    pub(crate) fn prepare_or_replay(
        self,
        db: &Connection,
        stopped: &dyn Fn() -> bool,
    ) -> Result<RouteEditDelivery> {
        self.prepare_or_replay_mode(db, stopped, false)
    }

    pub(crate) fn prepare_or_replay_trim(
        self, db: &Connection, stopped: &dyn Fn() -> bool,
    ) -> Result<RouteEditDelivery> {
        self.prepare_or_replay_mode(db, stopped, true)
    }

    fn prepare_or_replay_mode(
        self, db: &Connection, stopped: &dyn Fn() -> bool, trim: bool,
    ) -> Result<RouteEditDelivery> {
        let snapshot = db.unchecked_transaction()?;
        ensure!(db::dataset(&snapshot)? == self.dataset, Rejected::OtherDataset);
        let command = self.command_id(if trim { "saved-line-trim-v1" } else { "saved-line-route-edit-v2" })?;
        if let Some(receipt) = opening_replacement::receipt(&snapshot, &command)? {
            let scope = snapshot.query_row(
                "SELECT repertoire_id,color FROM saved_opening_versions WHERE id=?1",
                [&self.line_id],
                |row| Ok(catalog::RepertoireScope { id: row.get(0)?, color: row.get(1)? }),
            )?;
            return Ok(RouteEditDelivery::Replay(route_edit_receipt(receipt, scope)));
        }
        Ok(RouteEditDelivery::Prepared(self.prepare_route_until(&snapshot, stopped, trim).map_err(reject_unavailable_route)?))
    }

    #[cfg(test)]
    fn prepare_route(self, db: &Connection) -> Result<Prepared> {
        self.prepare_route_until(db, &|| false, false)
    }

    fn prepare_route_until(self, db: &Connection, stopped: &dyn Fn() -> bool, trim: bool) -> Result<Prepared> {
        ensure!(db::dataset(db)? == self.dataset, Rejected::OtherDataset);
        let command = self.command_id(if trim { "saved-line-trim-v1" } else { "saved-line-route-edit-v2" })?;
        let (repertoire, name, color, route, start_at) = db
            .query_row(
                "SELECT repertoire_id,name,color,
                        CASE WHEN octet_length(route)<=?2 THEN route END,start_at
                 FROM saved_opening_versions WHERE id=?1",
                (&self.line_id, catalog::MAX_PUBLISHED_ROUTE_BYTES),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, usize>(4)?,
                    ))
                },
            )
            .optional()?
            .ok_or(Rejected::Stale)?;
        let mut input = catalog::OpeningInput {
            name,
            color,
            route: serde_json::from_str(&route.ok_or(catalog::RouteUnavailable)?)?,
            start_at,
        };
        let withheld = study_disclosure::withheld_opening_positions(db)?;
        let check = || {
            ensure!(!stopped(), crate::writer::Unavailable);
            Ok(())
        };
        ensure!(
            !chess::route_crosses_positions(&input.route, &withheld, &check)?,
            study_disclosure::OpeningAnswerWithheld
        );
        if trim {
            ensure!(self.moves.len() < input.route.moves.len() && input.route.moves.starts_with(&self.moves),
                Rejected::Invalid("Select the first saved move to delete.".into()));
        } else {
            ensure!(
                self.moves.get(..input.start_at) == input.route.moves.get(..input.start_at),
                Rejected::Invalid("Keep the starting moves of this continuation.".into())
            );
            reject_reply_change(&input, &self.moves, stopped)?;
        }
        let (old, mut positions) = catalog::prepare_opening_save_until(&input, stopped)?;
        let first_practice = input.start_at + usize::from(
            (input.start_at % 2 == 0) != (chess::color_name(chess::position(&input.route.fen)?.turn()) == input.color));
        input.route.moves = self.moves;
        let next = if trim && input.route.moves.len() <= first_practice {
            None
        } else {
            let (next, next_positions) = catalog::prepare_opening_save_until(&input, stopped)
                .map_err(|problem| Rejected::Invalid(problem.to_string()))?;
            study_disclosure::check_opening_positions(&next_positions, &withheld)?;
            positions.extend(next_positions);
            Some(next)
        };
        let replies: BTreeMap<_, _> = next.iter().flat_map(|plan| &plan.cards)
            .map(|card| (card.position.as_str(), card.id(&repertoire)))
            .collect();
        let mut removed = BTreeSet::new();
        for card in &old.cards {
            ensure!(!stopped(), crate::writer::Unavailable);
            let id = card.id(&repertoire);
            match replies.get(card.position.as_str()) {
                Some(reply) if reply != &id => {
                    return Err(Rejected::Invalid(
                        "Use the repertoire move editor to replace this learner reply.".into(),
                    )
                    .into());
                }
                Some(_) => {}
                None => {
                    removed.insert(id);
                }
            }
        }
        Ok(Prepared {
            dataset: self.dataset,
            command,
            line: self.line_id,
            repertoire,
            revision: self.revision,
            color: input.color,
            next,
            trim,
            positions,
            removed,
        })
    }
}

fn reject_reply_change(
    input: &catalog::OpeningInput,
    proposed: &[String],
    stopped: &dyn Fn() -> bool,
) -> Result<()> {
    let mut board = chess::position(&input.route.fen)?;
    for (ply, (saved, played)) in input.route.moves.iter().zip(proposed).enumerate() {
        ensure!(!stopped(), crate::writer::Unavailable);
        let saved = chess::parse_move(&board, saved)?;
        let matches = chess::parse_move(&board, played).is_ok_and(|played| played == saved);
        if !matches {
            ensure!(
                ply < input.start_at || chess::color_name(board.turn()) != input.color,
                Rejected::Invalid(
                    "Use the repertoire move editor to replace this learner reply.".into()
                )
            );
            break;
        }
        board.play_unchecked(saved);
    }
    Ok(())
}

fn reject_unavailable_route(error: anyhow::Error) -> anyhow::Error {
    if error.is::<catalog::RouteUnavailable>() {
        Rejected::Invalid("A saved route needed for this edit is unavailable. Refresh the repertoire and reopen the line.".into()).into()
    } else {
        error
    }
}

pub fn apply(db: &mut Connection, edit: Prepared) -> Result<Value> {
    commit(db, edit).map_err(|error| {
        if error.is::<catalog::OverBudget>() || error.is::<opening_replacement::OverBudget>() {
            Rejected::OverBudget.into()
        } else {
            reject_unavailable_route(error)
        }
    })
}

fn commit(db: &mut Connection, edit: Prepared) -> Result<Value> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure!(db::dataset(&tx)? == edit.dataset, Rejected::OtherDataset);
    if let Some(receipt) = opening_replacement::receipt(&tx, &edit.command)? {
        return Ok(receipt);
    }
    let withheld = study_disclosure::withheld_opening_positions(&tx)?;
    study_disclosure::check_opening_positions(&edit.positions, &withheld)?;
    ensure!(
        opening_replacement::revision(&tx, &edit.repertoire)? == edit.revision
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)",
                [&edit.line],
                |r| r.get::<_, bool>(0)
            )?,
        Rejected::Stale
    );
    let mut existing = None;
    if let Some(next) = &edit.next {
        let (destination, _) = catalog::opening_destination(&tx, next, Some(&edit.repertoire))?;
        ensure!(destination != edit.line,
            Rejected::Invalid("Change at least one move before saving.".into()));
        let target = tx.query_row(
            "SELECT archived,name FROM saved_opening_versions WHERE id=?1",
            [&destination], |r| Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?)),
        ).optional()?;
        if let Some((false, name)) = target {
            ensure!(edit.trim, Rejected::Invalid(format!("Those moves already belong to the saved line “{name}”.")));
            existing = Some(destination);
        }
    }
    let before = tx.total_changes();
    let mut retire = Vec::new();
    // Bounded indexed probes over only cards the edit removes. Ignore
    // unpublished batch references and archived lines when checking support.
    let mut remaining = 2048usize;
    for card in &edit.removed {
        let mut support = tx.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM authored_openings WHERE id=m.line)
             FROM opening_reply_line m WHERE m.card=?1 AND m.line<>?2 LIMIT ?3",
        )?;
        let mut others = support.query((card, &edit.line, remaining + 1))?;
        let mut shared = false;
        while let Some(row) = others.next()? {
            remaining = remaining.checked_sub(1).ok_or(Rejected::OverBudget)?;
            if row.get::<_, bool>(0)? {
                shared = true;
                break;
            }
        }
        if !shared {
            retire.push(card);
        }
    }
    // Defer edge reclamation before removing membership. Even a line with
    // a single learner reply can have a long standard-start lead-in.
    ensure!(
        crate::opening_edges::reserve(&tx, &edit.repertoire, &edit.color, &edit.line)?,
        crate::writer::Unavailable
    );
    opening_catalog::archive_line(&tx, &edit.line)?;
    for card in retire {
        opening_authoring::retire_reply(&tx, card, before)?;
    }
    let used = (tx.total_changes() - before) as usize;
    let remaining = catalog::ONLINE_WRITE_LIMIT
        .checked_sub(used + 1)
        .ok_or(Rejected::OverBudget)?;
    let id = match (existing, &edit.next) {
        (Some(id), _) => id,
        (None, Some(next)) => opening_authoring::apply_line(&tx, next, Some(&edit.repertoire), Some(remaining))?.id,
        (None, None) => edit.line.clone(),
    };
    let revision = opening_replacement::revision(&tx, &edit.repertoire)?;
    let mut receipt = json!({"id":id,"revision":revision,"requeued":0});
    if edit.trim {
        receipt["kind"] = json!("route_trimmed");
        receipt["archived"] = json!(edit.next.is_none());
    }
    opening_replacement::record_receipt(&tx, &edit.command, &receipt)?;
    catalog::check_opening_write_budget(&tx, before)?;
    tx.commit()?;
    Ok(receipt)
}

#[cfg(test)]
#[path = "opening_edit_tests.rs"]
mod tests;
