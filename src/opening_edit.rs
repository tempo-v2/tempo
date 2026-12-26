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
mod tests {
    use super::*;
    fn authored(db: &Connection, name: &str, moves: &str, rep: Option<&str>) -> Result<String> {
        catalog::save_opening(
            db,
            &catalog::OpeningInput {
                name: name.into(),
                color: "white".into(),
                start_at: 0,
                route: chess::Route {
                    fen: String::new(),
                    moves: moves.split_whitespace().map(str::to_string).collect(),
                },
            },
            rep,
        )
    }

    fn command(db: &Connection, line: &str, revision: i64, moves: &str) -> Result<Prepared> {
        Edit {
            dataset: db::dataset(db)?,
            line_id: line.into(),
            revision,
            moves: moves.split_whitespace().map(str::to_string).collect(),
        }
        .prepare_route(db)
    }

    #[test]
    fn route_edit_stops_during_saved_route_validation() -> Result<()> {
        let files = tempfile::tempdir()?;
        let db = db::Database::init(&files.path().join("route-edit-stop.db"))?;
        let moves = "e2e4 e7e5 g1f3 b8c6 f1b5";
        let line = authored(&db, "Fixture", moves, None)?;
        let command = || -> Result<Edit> {
            Ok(Edit {
                dataset: db::dataset(&db)?,
                revision: opening_replacement::revision(&db, &line)?,
                line_id: line.clone(),
                moves: moves.split_whitespace().map(str::to_owned).collect(),
            })
        };
        let before = db.total_changes();
        let checks = std::cell::Cell::new(0);
        let cancelled = command()?.prepare_or_replay(&db, &|| {
            checks.set(checks.get() + 1);
            checks.get() == 3
        });
        assert!(
            matches!(cancelled, Err(error) if error.is::<crate::writer::Unavailable>()),
            "Saved route edit did not stop during move validation"
        );
        assert!(matches!(
            command()?.prepare_or_replay(&db, &|| false)?,
            RouteEditDelivery::Prepared(_)
        ));
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn shared_reply_locates_one_current_authored_route() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("shared.db"))?;
        let root = authored(&db, "Piano", "e2e4 e7e5 g1f3", None)?;
        let sibling = authored(&db, "Sicilian", "e2e4 c7c5 g1f3", Some(&root))?;
        let card: String = db.query_row(
            "SELECT id FROM active_cards WHERE repertoire_id=?1 AND answers=json_array('e2e4')",
            [&root],
            |row| row.get(0),
        )?;
        let dataset = db::dataset(&db)?;
        let Located::Editable { id, ply, .. } = locate(
            &mut db,
            Locate {
                dataset: dataset.clone(),
                card: card.clone(),
                version: None,
            },
        )?
        else {
            anyhow::bail!("A shared reply should open an editor");
        };
        assert_eq!(id, root.min(sibling));
        assert_eq!(ply, 0);
        let route: String = db.query_row(
            "SELECT canonical_route FROM openings WHERE id=?1",
            [&id],
            |row| row.get(0),
        )?;
        let oversized = route + &" ".repeat(catalog::MAX_PUBLISHED_ROUTE_BYTES);
        for unavailable in [None, Some(oversized)] {
            db.execute("UPDATE openings SET canonical_route=?2 WHERE id=?1", (&id, unavailable))?;
            let writes = db.total_changes();
            assert!(matches!(
                locate(&db, Locate { dataset: dataset.clone(), card: card.clone(), version: None })?,
                Located::Unavailable
            ));
            assert_eq!(db.total_changes(), writes);
        }
        Ok(())
    }

    #[test]
    fn reactivating_an_archived_route_preserves_the_editing_lines_label() -> Result<()> {
        for sibling_name in ["Alpha", "Beta"] {
            let dir = tempfile::tempdir()?;
            let mut db = db::Database::init(&dir.path().join("labels.db"))?;
            let root = authored(&db, "Alpha", "e2e4 e7e5", None)?;
            let sibling = authored(&db, sibling_name, "e2e4 c7c5", Some(&root))?;
            let revision = opening_replacement::revision(&db, &root)?;
            let first = command(&db, &root, revision, "e2e4 e7e5 g1f3")?;
            apply(&mut db, first)?;
            let revision = opening_replacement::revision(&db, &root)?;
            let second = command(&db, &sibling, revision, "e2e4 e7e5")?;
            let original: String = db.query_row(
                "UPDATE openings SET canonical_route=NULL WHERE id=?1 RETURNING route",
                [&root],
                |row| row.get(0),
            )?;
            let before = opening_replacement::revision(&db, &root)?;
            let blocked = command(&db, &sibling, revision, "e2e4 e7e5")?;
            assert!(matches!(
                apply(&mut db, blocked),
                Err(error) if matches!(error.downcast_ref::<Rejected>(), Some(Rejected::Invalid(_)))
            ));
            assert_eq!(opening_replacement::revision(&db, &root)?, before);
            db.execute("UPDATE openings SET canonical_route=?2 WHERE id=?1", (&root, original))?;
            let receipt = apply(&mut db, second)?;
            assert_eq!(receipt["id"], root);
            let seen = db.total_changes();
            let replay = command(&db, &sibling, revision, "e2e4 e7e5")?;
            assert_eq!(apply(&mut db, replay)?, receipt);
            assert_eq!(db.total_changes(), seen);
            let active = catalog::openings(&db, "")?;
            assert_eq!(
                active.iter().find(|row| row.id == root).unwrap().name,
                sibling_name
            );
            assert_eq!(
                db.query_row("SELECT name FROM openings WHERE id=?1", [&root], |r| r
                    .get::<_, String>(
                    0
                ))?,
                "Alpha"
            );
            let revision = opening_replacement::revision(&db, &root)?;
            let next = command(&db, &root, revision, "e2e4 e7e5 g1f3 b8c6")?;
            let next_id = apply(&mut db, next)?;
            let active = catalog::openings(&db, "")?;
            assert_eq!(
                active
                    .iter()
                    .find(|row| row.id == next_id["id"])
                    .unwrap()
                    .name,
                sibling_name
            );
        }
        Ok(())
    }

    fn learning_row(db: &Connection, card: &str) -> Result<(f64, f64, i64, i64)> {
        Ok(db.query_row("SELECT stability,difficulty,last_at,due_at FROM learning WHERE card_id=?1", [card],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?)
    }

    #[test]
    fn trimmed_migrated_conflicts_retire_exact_replies_and_keep_their_holds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("conflicts.db");
        let old = Connection::open(&path)?;
        // In the original schema only Games had a source URL. Tactics
        // acquired it during the later source migration.
        old.execute_batch(
            &include_str!("schema.sql")
                .replace("game_ply INTEGER, source_url TEXT", "game_ply INTEGER"),
        )?;
        old.pragma_update(None, "application_id", 0x544d5032)?;
        old.execute("INSERT INTO metadata VALUES('legacy')", [])?;
        let mut ids = vec![];
        let mut position = String::new();
        for (id, reply) in [("alpha", "g1f3"), ("beta", "f1c4")] {
            let route = chess::Route {
                fen: String::new(),
                moves: ["e2e4", "e7e5", reply].map(str::to_owned).to_vec(),
            };
            old.execute(
                "INSERT INTO openings VALUES(?1,'alpha',?1,'white',?2,0)",
                (id, serde_json::to_string(&route)?),
            )?;
            let plan = catalog::prepare_opening(&catalog::OpeningInput {
                name: id.into(),
                color: "white".into(),
                route,
                start_at: 0,
            })?;
            for card in &plan.cards {
                old.execute("INSERT OR IGNORE INTO cards(id,kind,title,color,fen,position_id,answers,repertoire_id,answer_version,context)
                    VALUES (?1,'opening',?2,'white',?3,?4,?5,'alpha',?6,?7)",
                    (card.id("alpha"),id,&card.fen,&card.position,&card.answers,&card.version,&card.context))?;
            }
            let last = plan.cards.last().unwrap();
            position = last.position.clone();
            ids.push(last.id("alpha"));
        }
        old.execute("INSERT INTO learning VALUES(?1,3.0,2.0,100,200)", [&ids[0]])?;
        drop(old);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        let retained = learning_row(&db, &ids[0])?;
        assert_eq!((retained.0, retained.1, retained.2), (3.0, 2.0, 100));
        let state = |db: &Connection, id: &str| {
            db.query_row(
                "SELECT quarantined,opening_retired FROM cards WHERE id=?1",
                [id],
                |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?)),
            )
        };
        for id in &ids {
            assert_eq!(state(&db, id)?, (true, false));
        }
        for (index, (line, trimmed)) in [("alpha", "e2e4 e7e5"), ("beta", "e2e4")]
            .into_iter()
            .enumerate()
        {
            let revision = opening_replacement::revision(&db, "alpha")?;
            let remove = command(&db, line, revision, trimmed)?;
            let receipt = apply(&mut db, remove)?;
            assert_eq!(state(&db, &ids[index])?, (true, true));
            let current = catalog::current_opening_reply(&db, "alpha", &position)?;
            if index == 0 {
                assert_eq!(current.unwrap().id, ids[1]);
            } else {
                assert!(current.is_none());
                let short = receipt["id"].as_str().unwrap();
                let revision = receipt["revision"].as_i64().unwrap();
                let restore = command(&db, short, revision, "e2e4 e7e5 g1f3")?;
                assert!(
                    apply(&mut db, restore)
                        .unwrap_err()
                        .is::<catalog::OpeningConflict>()
                );
                assert_eq!(state(&db, &ids[0])?, (true, true));
                let alternative = command(&db, short, revision, "e2e4 e7e5 b1c3")?;
                apply(&mut db, alternative)?;
                let accepted = catalog::current_opening_reply(&db, "alpha", &position)?.unwrap();
                assert!(!accepted.quarantined);
                assert_eq!(accepted.answers, "[\"b1c3\"]");
            }
        }
        assert_eq!(learning_row(&db, &ids[0])?, retained);
        Ok(())
    }

    #[test]
    fn edit_migrated_line_preserves_shared_replies_and_replays_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("repertoire.db");
        let old = db::Database::predecessor(&path, 43)?;
        let id = authored(&old, "Italian", "e2e4 e7e5 g1f3 b8c6 f1c4", None)?;
        let sibling = authored(&old, "Petroff", "e2e4 e7e5 g1f3 g8f6", Some(&id))?;
        let old_card: String = old.query_row(
            "SELECT id FROM cards WHERE answers=json_array('f1c4')",
            [],
            |r| r.get(0),
        )?;
        old.execute(
            "INSERT INTO learning VALUES(?1,4.5,3.2,100,900000)",
            [&old_card],
        )?;
        drop(old);
        db::Database::migrate_games(&path)?;
        let mut db = db::Database::init(&path)?;
        let retained = learning_row(&db, &old_card)?;
        assert_eq!((retained.0, retained.1, retained.2), (4.5, 3.2, 100));
        let rev = opening_replacement::revision(&db, &id)?;
        let unchanged = command(&db, &id, rev, "e2e4 e7e5 g1f3 b8c6 f1c4")?;
        assert!(apply(&mut db, unchanged).is_err());
        let competing = command(&db, &id, rev, "e2e4 e7e5 g1f3")?;
        let different_reply = "e2e4 e7e5 g1f3 d7d6 f1b5";
        let first = command(&db, &id, rev, different_reply)?;
        let retry = command(&db, &id, rev, different_reply)?;
        let receipt = apply(&mut db, first)?;
        assert_eq!(receipt["revision"], rev + 2);
        let after = db.total_changes();
        assert_eq!(apply(&mut db, retry)?, receipt);
        assert_eq!(db.total_changes(), after);
        assert!(apply(&mut db, competing).unwrap_err().is::<Rejected>());
        let next = receipt["id"].as_str().unwrap();
        let lines = catalog::openings(&db, "")?;
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().any(|line| line.id == sibling));
        let replaced = lines.iter().find(|line| line.id == next).unwrap();
        assert_eq!(replaced.name, "Italian");
        assert_eq!(replaced.route.moves.last().unwrap(), "f1b5");
        assert_eq!(replaced.revision, receipt["revision"].as_i64().unwrap());
        assert!(db.query_row("SELECT opening_retired=1 FROM cards WHERE id=?1", [&old_card], |r| r.get::<_,bool>(0))?);
        assert_eq!(learning_row(&db, &old_card)?, retained);
        let conflict = command(&db, next, replaced.revision, "d2d4 d7d5");
        assert!(matches!(
            conflict.err().unwrap().downcast_ref::<Rejected>(),
            Some(Rejected::Invalid(_))
        ));
        assert_eq!(opening_replacement::revision(&db, &id)?, replaced.revision);
        let shorten = command(&db, next, replaced.revision, "e2e4")?;
        let shortened = apply(&mut db, shorten)?;
        assert!(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM active_cards WHERE answers=json_array('g1f3'))",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        let extend = command(
            &db,
            shortened["id"].as_str().unwrap(),
            shortened["revision"].as_i64().unwrap(),
            "e2e4 c7c5",
        )?;
        apply(&mut db, extend)?;
        Ok(())
    }

    #[test]
    fn long_lead_in_edit_and_predecessor_trim_bound_physical_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("long-edit.db"))?;
        let mut moves = ["g1f3", "g8f6", "f3g1", "f6g8"].repeat(40)
            .into_iter().map(str::to_owned).collect::<Vec<_>>();
        let start_at = moves.len();
        moves.extend(["e2e4".to_owned(), "e7e5".to_owned()]);
        let line = catalog::save_opening(&db, &catalog::OpeningInput {
            name: "Long lead-in".into(),
            color: "white".into(),
            start_at,
            route: chess::Route { fen: String::new(), moves: moves.clone() },
        }, None)?;
        let dataset = db::dataset(&db)?;
        let revision = opening_replacement::revision(&db, &line)?;
        let request = |moves| Edit {
            dataset: dataset.clone(), line_id: line.clone(), revision, moves,
        };
        let edge_count = |db: &Connection| db.query_row(
            "SELECT count(*) FROM opening_line_edge WHERE line=?1",
            [&line], |row| row.get::<_, usize>(0),
        );
        assert_eq!(edge_count(&db)?, moves.len() + 1);
        // SQLite counts physical writes even when the edit rolls back.
        moves.push("g1f3".into());
        let edit = request(moves).prepare_route(&db)?;
        let before = db.total_changes();
        let rejected = apply(&mut db, edit).unwrap_err();
        assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
        assert!(matches!(rejected.downcast_ref::<Rejected>(), Some(Rejected::OverBudget)));
        assert_eq!(opening_replacement::revision(&db, &line)?, revision);
        let trim = || request(Vec::new());
        let RouteEditDelivery::Prepared(plan) = trim().prepare_or_replay_trim(&db, &|| false)? else {
            anyhow::bail!("Unaccepted trim must prepare");
        };
        let before = db.total_changes();
        let receipt = apply(&mut db, plan)?;
        assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
        assert_eq!(receipt["archived"], true);
        assert_eq!(edge_count(&db)?, start_at + 3);
        assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)",
            [&line], |row| row.get::<_, bool>(0))?);
        let before = db.total_changes();
        let RouteEditDelivery::Replay(replayed) = trim().prepare_or_replay_trim(&db, &|| false)? else {
            anyhow::bail!("Accepted predecessor trim must replay");
        };
        assert_eq!(replayed["id"], receipt["id"]);
        assert_eq!(replayed["revision"], receipt["revision"]);
        assert_eq!(db.total_changes(), before);
        Ok(())
    }

    #[test]
    fn denied_combined_edit_never_spends_more_than_its_physical_row_budget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("budget.db"))?;
        let old=chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4 Nf6 5. O-O Be7 6. Re1 b5 7. Bb3 d6 8. c3 O-O 9. h3 Nb8 10. d4 Nbd7 11. Nbd2 Bb7 12. Bc2 Re8 13. Nf1 Bf8 14. Ng3 g6 15. Bg5 h6 16. Bd2 *")?.main;
        let id = authored(&db, "Spanish", &old.moves.join(" "), None)?;
        let rev = opening_replacement::revision(&db, &id)?;
        let new = chess::parse_gap_pgn("1. e4 c5 2. Nf3 d6 3. d4 cxd4 4. Nxd4 Nf6 5. Nc3 a6 6. Be3 e6 7. f3 b5 8. Qd2 Nbd7 9. O-O-O Bb7 10. g4 h6 11. h4 b4 12. Na4 Qa5 13. b3 Nc5 14. a3 Nxa4 15. bxa4 Qxa4 16. axb4 *")?.main.moves.join(" ");
        let probe = command(&db, &id, rev, &new)?;
        {
            // Negative control: removing the shared write allowance from
            // retirement and publication permits more than 128 physical writes.
            let tx = db.transaction()?;
            let before = tx.total_changes();
            tx.execute("UPDATE openings SET archived=1 WHERE id=?1", [&id])?;
            for card in &probe.removed {
                opening_catalog::retire_reply(&tx, card)?;
                crate::queue_store::cancel(&tx, card)?;
            }
            catalog::apply_opening(&tx, probe.next.as_ref().unwrap(), Some(&id), false)?;
            assert!(tx.total_changes() - before > catalog::ONLINE_WRITE_LIMIT as u64);
            tx.rollback()?;
        }
        let change = command(&db, &id, rev, &new)?;
        let before = db.total_changes();
        let rejection = apply(&mut db, change).unwrap_err();
        assert!(matches!(
            rejection.downcast_ref::<Rejected>(),
            Some(Rejected::OverBudget)
        ));
        // SQLite total_changes includes trigger work even on rolled-back writes.
        assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
        assert_eq!(opening_replacement::revision(&db, &id)?, rev);
        assert_eq!(catalog::openings(&db, "")?[0].id, id);

        // The new trim path must share the writer's single physical allowance,
        // even when all authored learner replies would be retired.
        let card = probe.removed.iter().next().expect("retiring a learner reply");
        db.execute("INSERT INTO learning VALUES(?1,4.5,3.2,100,900000)", [card])?;
        let retained = learning_row(&db, card)?;
        let receipts: i64 = db.query_row("SELECT count(*) FROM gap_save_receipt", [], |r| r.get(0))?;
        let trim = Edit { dataset: db::dataset(&db)?, line_id: id.clone(), revision: rev, moves: vec![] };
        let RouteEditDelivery::Prepared(plan) = trim.prepare_or_replay_trim(&db, &|| false)? else {
            anyhow::bail!("No trim receipt should exist before editing");
        };
        let before = db.total_changes();
        let rejection = apply(&mut db, plan).unwrap_err();
        assert!(matches!(rejection.downcast_ref::<Rejected>(), Some(Rejected::OverBudget)));
        assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
        assert_eq!(opening_replacement::revision(&db, &id)?, rev);
        assert_eq!(catalog::openings(&db, "")?[0].id, id);
        assert_eq!(db.query_row("SELECT count(*) FROM gap_save_receipt", [], |r| r.get::<_, i64>(0))?, receipts);
        assert_eq!(learning_row(&db, card)?, retained);
        assert!(!db.query_row("SELECT opening_retired FROM cards WHERE id=?1", [card], |r| r.get::<_, bool>(0))?);

        let shorter = &old.moves[..old.moves.len() - 2];
        let dataset = db::dataset(&db)?;
        let request = || Edit { dataset: dataset.clone(), line_id: id.clone(), revision: rev, moves: shorter.to_vec() };
        let RouteEditDelivery::Prepared(plan) = request().prepare_or_replay_trim(&db, &|| false)? else {
            anyhow::bail!("New trim should prepare");
        };
        let before = db.total_changes();
        let receipt = apply(&mut db, plan)?;
        assert!(db.total_changes() - before <= catalog::ONLINE_WRITE_LIMIT as u64);
        let before = db.total_changes();
        let RouteEditDelivery::Replay(replayed) = request().prepare_or_replay_trim(&db, &|| false)? else {
            anyhow::bail!("Accepted trim should replay");
        };
        assert_eq!(replayed["id"], receipt["id"]);
        assert_eq!(replayed["revision"], receipt["revision"]);
        assert_eq!(db.total_changes(), before);
        assert_eq!(learning_row(&db, card)?, retained);
        Ok(())
    }

    #[test]
    fn predecessor_edit_can_only_replay_exact_accepted_receipt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = db::Database::init(&dir.path().join("replay.db"))?;
        let id = authored(&db, "First reply", "e2e4", None)?;
        let revision = opening_replacement::revision(&db, &id)?;
        let mut old = Edit {
            dataset: db::dataset(&db)?,
            line_id: id,
            revision,
            moves: vec!["d2d4".into()],
        };
        assert!(matches!(
            old.replay_predecessor(&db)
                .unwrap_err()
                .downcast_ref::<Rejected>(),
            Some(Rejected::Superseded)
        ));
        let hash = old.command_id("saved-line-edit-v1")?;
        let receipt = json!({"id":"previous-edit","revision":revision + 2,"requeued":0});
        opening_replacement::record_receipt(&db, &hash, &receipt)?;
        let writes = db.total_changes();
        assert_eq!(old.replay_predecessor(&db)?, receipt);
        assert_eq!(db.total_changes(), writes);
        old.moves[0] = "g1f3".into();
        assert!(matches!(
            old.replay_predecessor(&db)
                .unwrap_err()
                .downcast_ref::<Rejected>(),
            Some(Rejected::Superseded)
        ));
        Ok(())
    }

    #[test]
    fn unrelated_catalog_routes_are_never_parsed_and_failed_writes_roll_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("paths.db"))?;
        let id = authored(&db, "Italian", "e2e4 e7e5 g1f3", None)?;
        let sibling = authored(&db, "Sicilian", "e2e4 c7c5", Some(&id))?;
        db.execute("UPDATE openings SET canonical_route=json_object('fen','poison','moves',json_array('invalid')) WHERE id=?1",[sibling])?;
        // Negative control: the existing repertoire-wide replacement planner
        // fails on the poisoned sibling; the addressed editor must succeed.
        assert!(opening_replacement::plan(&db, &id, "white", &Default::default(), &[]).is_err());
        let rev = opening_replacement::revision(&db, &id)?;
        db.execute_batch("CREATE TRIGGER fail_edit BEFORE INSERT ON gap_save_receipt BEGIN SELECT RAISE(ABORT,'injected receipt failure');END;")?;
        let change = command(&db, &id, rev, "e2e4 e7e6 f1c4")?;
        assert!(
            apply(&mut db, change)
                .unwrap_err()
                .to_string()
                .contains("injected receipt failure")
        );
        assert_eq!(opening_replacement::revision(&db, &id)?, rev);
        assert_eq!(
            db.query_row("SELECT count(*) FROM active_cards", [], |r| r
                .get::<_, usize>(0))?,
            2
        );
        db.execute_batch("DROP TRIGGER fail_edit")?;
        let change = command(&db, &id, rev, "e2e4 e7e6 f1c4")?;
        apply(&mut db, change)?;
        Ok(())
    }
}
