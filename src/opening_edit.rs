//! Replace one saved line. Authored routes and reply identities are immutable:
//! archive the old route and publish its replacement in the same transaction.
use crate::{catalog, chess, db, opening_replacement, queue_store};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug)]
pub enum Rejected {
    OtherDataset,
    Invalid(String),
    Stale,
    OverBudget,
}
impl std::fmt::Display for Rejected {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::OtherDataset => {
                "This save belongs to a different dataset. Retry it in the original dataset."
            }
            Self::Invalid(message) => message,
            Self::Stale => {
                "The saved repertoire changed. Reopen the line to edit its current moves."
            }
            Self::OverBudget => "This edit exceeds the online limit for changing a saved line.",
        })
    }
}
impl std::error::Error for Rejected {}

#[derive(Deserialize)]
pub struct Locate {
    dataset: String,
    card: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Located {
    Unavailable,
    Shared,
    Editable {
        dataset: String,
        id: String,
        revision: i64,
        name: String,
        color: String,
        route: chess::Route,
        start_at: usize,
        ply: usize,
    },
}

// This is an explicit authoring read. It has no access to Study's runs or attempts.
pub fn locate(db: &mut Connection, input: Locate) -> Result<Located> {
    if input.dataset.len() > 64 || input.card.len() != 64 {
        return Ok(Located::Unavailable);
    }
    let tx = db.transaction()?;
    if db::dataset(&tx)? != input.dataset {
        return Ok(Located::Unavailable);
    }
    let Some(position) = tx
        .query_row(
            "SELECT position_id FROM active_cards WHERE id=?1 AND kind='opening'",
            [&input.card],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(Located::Unavailable);
    };
    let mut references = tx.prepare(
        "SELECT o.id FROM (SELECT line FROM opening_reply_line WHERE card=?1 LIMIT 65) m
         LEFT JOIN authored_openings o ON o.id=m.line",
    )?;
    let mut rows = references.query([&input.card])?;
    let mut line = None;
    let mut checked = 0;
    while let Some(row) = rows.next()? {
        checked += 1;
        if checked > 64 {
            return Ok(Located::Unavailable);
        }
        if let Some(id) = row.get::<_, Option<String>>(0)? {
            if line.replace(id).is_some() {
                return Ok(Located::Shared);
            }
        }
    }
    let Some(id) = line else {
        return Ok(Located::Unavailable);
    };
    let (repertoire, name, color, route, start_at) = tx.query_row(
        "SELECT repertoire_id,name,color,route,start_at FROM saved_opening_versions WHERE id=?1",
        [&id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, usize>(4)?,
            ))
        },
    )?;
    let route: chess::Route = serde_json::from_str(&route)?;
    ensure!(
        route.moves.len() <= chess::MAX_PLIES,
        "Invalid saved line length"
    );
    let mut board = chess::position(&route.fen)?;
    for (ply, movement) in route.moves.iter().enumerate() {
        if ply >= start_at && chess::position_id(&board) == position {
            return Ok(Located::Editable {
                dataset: input.dataset,
                id,
                revision: opening_replacement::revision(&tx, &repertoire)?,
                name,
                color,
                route,
                start_at,
                ply,
            });
        }
        let movement = chess::parse_move(&board, movement)?;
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
    next: catalog::OpeningPlan,
    removed: BTreeMap<String, Option<String>>,
}

impl Prepared {
    pub(crate) fn repertoire_scope(&self) -> catalog::RepertoireScope {
        catalog::RepertoireScope {
            id: self.repertoire.clone(),
            color: self.next.color.clone(),
        }
    }
}

impl Edit {
    pub fn prepare(self, db: &Connection) -> Result<Prepared> {
        ensure!(db::dataset(db)? == self.dataset, Rejected::OtherDataset);
        let (repertoire, name, color, route, start_at) = db
            .query_row(
                "SELECT repertoire_id,name,color,route,start_at FROM saved_opening_versions WHERE id=?1",
                [&self.line_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, usize>(4)?,
                    ))
                },
            )
            .optional()?
            .ok_or(Rejected::Stale)?;
        let mut input = catalog::OpeningInput {
            name,
            color,
            route: serde_json::from_str(&route)?,
            start_at,
        };
        ensure!(
            self.moves.get(..input.start_at) == input.route.moves.get(..input.start_at),
            Rejected::Invalid("Keep the starting moves of this continuation.".into())
        );
        let old = catalog::prepare_opening(&input)?;
        input.route.moves = self.moves;
        let next = catalog::prepare_opening(&input)
            .map_err(|problem| Rejected::Invalid(problem.to_string()))?;
        let command = chess::id(&[
            "saved-line-edit-v1",
            &self.dataset,
            &self.line_id,
            &self.revision.to_string(),
            &serde_json::to_string(&input.route.moves)?,
        ]);
        let replies: BTreeMap<_, _> = next
            .cards
            .iter()
            .map(|card| (card.position.as_str(), card.id(&repertoire)))
            .collect();
        let retained: BTreeSet<_> = replies.values().collect();
        let removed = old
            .cards
            .iter()
            .filter_map(|card| {
                let old_id = card.id(&repertoire);
                (!retained.contains(&old_id))
                    .then(|| (old_id, replies.get(card.position.as_str()).cloned()))
            })
            .collect();
        Ok(Prepared {
            dataset: self.dataset,
            command,
            line: self.line_id,
            repertoire,
            revision: self.revision,
            next,
            removed,
        })
    }
}

pub fn apply(db: &mut Connection, edit: Prepared) -> Result<Value> {
    commit(db, edit).map_err(|error| {
        if error.is::<catalog::OverBudget>() || error.is::<opening_replacement::OverBudget>() {
            Rejected::OverBudget.into()
        } else {
            error
        }
    })
}

// Reserve the bounded Learning reset and addressed Queue projection/retry
// effects before publishing any replacement rows.
const CORRECTED_WORK_WRITES: usize = 32;

fn commit(db: &mut Connection, edit: Prepared) -> Result<Value> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure!(db::dataset(&tx)? == edit.dataset, Rejected::OtherDataset);
    if let Some(receipt) = opening_replacement::receipt(&tx, &edit.command)? {
        return Ok(receipt);
    }
    ensure!(
        opening_replacement::revision(&tx, &edit.repertoire)? == edit.revision
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM authored_openings WHERE id=?1)",
                [&edit.line],
                |r| r.get::<_, bool>(0)
            )?,
        Rejected::Stale
    );
    let (destination, _) = catalog::opening_destination(&tx, &edit.next, Some(&edit.repertoire))?;
    ensure!(
        destination != edit.line,
        Rejected::Invalid("Change at least one move before saving.".into())
    );
    let target = tx
        .query_row(
            "SELECT archived,name FROM saved_opening_versions WHERE id=?1",
            [&destination],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((archived, name)) = &target {
        ensure!(
            *archived,
            Rejected::Invalid(format!(
                "Those moves already belong to the saved line “{name}”."
            ))
        );
    }
    let before = tx.total_changes();
    let mut retire = Vec::new();
    // Bounded indexed probes over only cards the edit removes. Ignore
    // unpublished batch references and archived lines when checking support.
    let mut remaining = 2048usize;
    for (card, replacement) in &edit.removed {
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
            let correction = if let Some(replacement) = replacement {
                let missed = db::has_opening_miss(&tx, card)?;
                (missed || queue_store::has_opening_work(&tx, card)?).then_some((
                    card.as_str(),
                    replacement.as_str(),
                    missed,
                ))
            } else {
                None
            };
            retire.push((card.as_str(), correction));
        }
    }
    tx.execute("UPDATE openings SET archived=1 WHERE id=?1", [&edit.line])?;
    let mut corrected = Vec::new();
    for (card, correction) in retire {
        opening_replacement::retire_reply(&tx, card, before)?;
        corrected.extend(correction);
    }
    let used = (tx.total_changes() - before) as usize;
    let remaining = catalog::ONLINE_WRITE_LIMIT
        .checked_sub(
            used + 1 + usize::from(target.is_some()) + corrected.len() * CORRECTED_WORK_WRITES,
        )
        .ok_or(Rejected::OverBudget)?;
    let id = catalog::apply_edited_line(&tx, &edit.next, &edit.repertoire, remaining)?;
    let revision = opening_replacement::revision(&tx, &edit.repertoire)?;
    if target.is_some() {
        tx.execute(
            "INSERT INTO opening_line_label(line,revision,name) VALUES(?1,?2,?3)",
            (&id, revision, &edit.next.name),
        )?;
    }
    let mut requeued = 0;
    let now = chrono::Utc::now().timestamp();
    for (old, replacement, missed) in corrected {
        if missed {
            db::reset_review(&tx, old)?;
            db::reset_review(&tx, replacement)?;
            requeued += 1;
        }
        queue_store::requeue_corrected_opening(&tx, replacement, missed, now)?;
    }
    let receipt = json!({"id":id,"revision":revision,"requeued":requeued});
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
        .prepare(db)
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
        assert_eq!(
            db.query_row(
                "SELECT due_at FROM learning WHERE card_id=?1",
                [&ids[0]],
                |r| r.get::<_, i64>(0)
            )?,
            200
        );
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
        let rev = opening_replacement::revision(&db, &id)?;
        let unchanged = command(&db, &id, rev, "e2e4 e7e5 g1f3 b8c6 f1c4")?;
        assert!(apply(&mut db, unchanged).is_err());
        let competing = command(&db, &id, rev, "e2e4 e7e5 g1f3")?;
        let different_reply = "e2e4 e7e5 g1f3 b8c6 f1b5";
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
        assert!(db.query_row("SELECT c.opening_retired=1 AND l.last_at=100 AND l.due_at=900000 FROM cards c JOIN learning l ON l.card_id=c.id WHERE c.id=?1",[&old_card],|r|r.get::<_,bool>(0))?);
        let conflict = command(&db, next, replaced.revision, "d2d4 d7d5")?;
        assert!(
            apply(&mut db, conflict)
                .unwrap_err()
                .is::<catalog::OpeningConflict>()
        );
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
    fn denied_combined_edit_never_spends_more_than_its_physical_row_budget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("budget.db"))?;
        let old=chess::parse_gap_pgn("1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Ba4 Nf6 5. O-O Be7 6. Re1 b5 7. Bb3 d6 8. c3 O-O 9. h3 Nb8 10. d4 Nbd7 11. Nbd2 Bb7 12. Bc2 Re8 13. Nf1 Bf8 14. Ng3 g6 15. Bg5 h6 16. Bd2 *")?.main;
        let id = authored(&db, "Spanish", &old.moves.join(" "), None)?;
        let rev = opening_replacement::revision(&db, &id)?;
        let new = "g1f3 d7d5 f3g5 b8d7 a2a3 f7f5 a1a2 g8f6 h2h4 e7e6 h1h3 e6e5 a3a4 h7h5 g5e4 e8e7 g2g3 f6g4 e4d6 f5f4 d2d4 a7a5 a2a1 e5e4 b2b4 h8h7 d6e8 b7b6 c1a3 g7g5 c2c3 a8a7";
        let probe = command(&db, &id, rev, new)?;
        {
            // Negative control: granting the catalog a second full allowance
            // after retirement consumes more than 128 physical row changes.
            let tx = db.transaction()?;
            let before = tx.total_changes();
            tx.execute("UPDATE openings SET archived=1 WHERE id=?1", [&id])?;
            for card in probe.removed.keys() {
                opening_replacement::retire_reply(&tx, card, before)?;
            }
            catalog::apply_opening(&tx, &probe.next, Some(&id), true)?;
            assert!(tx.total_changes() - before > catalog::ONLINE_WRITE_LIMIT as u64);
            tx.rollback()?;
        }
        let change = command(&db, &id, rev, new)?;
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
        Ok(())
    }

    #[test]
    fn editing_an_issued_reply_preserves_its_original_exercise_and_fences_grading() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = db::Database::init(&dir.path().join("issued.db"))?;
        let id = authored(&db, "First reply", "e2e4", None)?;
        let now = chrono::Utc::now().timestamp();
        crate::queue_store::seed_batch(&mut db)?;
        crate::daily_store::prepare_test_day(&mut db, now)?;
        let issued = serde_json::to_value(
            crate::review::next_at(
                &mut db,
                crate::study::Next {
                    after: None,
                    dataset: None,
                },
                now,
            )?
            .unwrap(),
        )?;
        let run = issued["opening"]["run"].as_i64().unwrap();
        let exercise = |db: &Connection| -> Result<String> {
            Ok(db.query_row(
                "SELECT exercise FROM opening_session_run WHERE id=?1",
                [run],
                |row| row.get(0),
            )?)
        };
        let original = exercise(&db)?;
        let rev = opening_replacement::revision(&db, &id)?;
        let change = command(&db, &id, rev, "d2d4")?;
        let saved = apply(&mut db, change)?;
        assert_eq!(saved["requeued"], 0);
        assert_eq!(exercise(&db)?, original);
        let action = crate::opening_line::Command {
            dataset: db::dataset(&db)?,
            run,
            revision: issued["opening"]["revision"].as_i64().unwrap(),
            action: json!({"kind":"play","movement":"e2e4"}),
        };
        let result = crate::review::opening_command_at(&mut db, action, now)?;
        assert!(result.to_string().contains("changed"), "{result}");
        assert_eq!(
            db.query_row("SELECT count(*) FROM learning", [], |r| r
                .get::<_, usize>(0))?,
            0
        );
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
        let change = command(&db, &id, rev, "e2e4 e7e5 f1c4")?;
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
        let change = command(&db, &id, rev, "e2e4 e7e5 f1c4")?;
        apply(&mut db, change)?;
        Ok(())
    }
}
