//! Address the confirmed wrong-side captures. No engine or
//! catalog scan is part of repair, and the stopped writer supplies exclusivity.
use crate::{
    catalog::{self, AuthoredTacticRevision, TacticInput, TacticPlan},
    chess::{self, Route},
    db::{self, Database},
    full_line_store::{self, CardPublication},
    queue_store::{self, RepairWork},
    study_store::{self, ActiveRepairAttempt},
    tactic_capture,
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

const INCIDENT_DATASET: &str = "0162a514fa332c8f7e0489c524244d77";
const INCIDENT_SCHEMA: i32 = 37;
const RECEIPT_SCHEMA: i32 = 38;
const PUBLISHED_VERSION: &str = "1";
const MAX_ROW_EFFECTS: u64 = 128;

struct Incident<'a> {
    attempt: i64,
    play: i64,
    card: &'a str,
    fen: &'static str,
    moves: &'static [&'static str],
    corrected_fen: &'static str,
}

const INCIDENTS: &[Incident<'static>] = &[
    Incident {
        attempt: 1928,
        play: 52,
        card: "d857423940ea0ceaba453ed99e0747893d1bfe38334bbae8ddf5aa817a6e9541",
        fen: "q3kbnr/6pp/1p6/1Np5/4PPb1/8/PP1P3P/R1B1K1NR b KQk - 0 1",
        moves: &["g4h3", "b5c7", "e8d8", "c7a8"],
        corrected_fen: "q3kbnr/6pp/1p6/1Np5/4PP2/7b/PP1P3P/R1B1K1NR w KQk - 1 2",
    },
    Incident {
        attempt: 1922,
        play: 51,
        card: "5ca9156c18579c54d8862edd522380d809f35f432acdd761499daa9a0350bc85",
        fen: "6k1/6p1/5P1p/8/5K2/3Q3P/1rp4n/8 w - - 0 1",
        moves: &["f6g7", "c2c1q"],
        corrected_fen: "6k1/6P1/7p/8/5K2/3Q3P/1rp4n/8 b - - 0 1",
    },
    Incident {
        attempt: 1918,
        play: 50,
        card: "785a973b9a4f9d5c4e032e7ef0af8730787a5cacbf8946a7b43e016aad0a9920",
        fen: "3k2r1/1pp2Qp1/p4n2/n7/4PpB1/2q4P/P4P2/1K5R b - - 0 1",
        moves: &["f6g4", "h1d1", "c3d3", "d1d3"],
        corrected_fen: "3k2r1/1pp2Qp1/p7/n7/4Ppn1/2q4P/P4P2/1K5R w - - 0 2",
    },
    Incident {
        attempt: 1915,
        play: 49,
        card: "4ef8a44b3bcf0eb99a22e85c3f557b29b81caf901171fdcf39ce63efd3ee4f2c",
        fen: "rnbq1r2/1ppp2kp/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 b Q - 0 1",
        moves: &["g7h8", "e3d4", "f8f6", "d4f6", "d8f6", "g1g8"],
        corrected_fen: "rnbq1r1k/1ppp3p/3n4/3B4/pP6/N1PpB3/P6P/R3K1R1 w Q - 1 2",
    },
];

// An immediately checkmated original solver, with a unique mate-in-one
// after the setup ply. Keep this proposal independent from the completed batch.
const MATE_REVERSAL_SCHEMA: i32 = 50;
const MATE_REVERSAL: &[Incident<'static>] = &[Incident {
    attempt: 1903,
    play: 46,
    card: "0e07b4b7b456c4809945fb4a6ab2d3ffd5bb741a8de5d2dbcf1b8fdb411321a9",
    fen: "7Q/pp2b1pp/1kp2q2/3p1B2/n7/5N2/PPP3PP/1K2R2R w - - 0 1",
    moves: &["f3h4", "f6b2"],
    corrected_fen: "7Q/pp2b1pp/1kp2q2/3p1B2/n6N/8/PPP3PP/1K2R2R b - - 1 1",
}];

impl Incident<'_> {
    fn route(&self) -> Route {
        Route {
            fen: self.fen.to_owned(),
            moves: self.moves.iter().map(ToString::to_string).collect(),
        }
    }
}

pub(crate) fn confirms(card: &str, route: &Route) -> bool {
    INCIDENTS
        .iter()
        .chain(MATE_REVERSAL)
        .any(|entry| entry.card == card && entry.route() == *route)
}

pub(crate) fn audit_mapping(db: &Connection, card: &str) -> Result<Option<(String, String)>> {
    Ok(db
        .query_row(
            "SELECT old_card,corrected_card FROM captured_tactic_repairs
         WHERE old_card=?1 OR corrected_card=?1 ORDER BY old_card LIMIT 1",
            [card],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

pub(crate) fn verifies_mapping(db: &Connection, original: &str, corrected: &str) -> Result<bool> {
    let Some(accepted) = receipt(db, original)? else {
        return Ok(false);
    };
    let entry = &accepted.entry;
    Ok(entry.corrected_card == corrected
        && confirms(original, &entry.old.content.route)
        && check_retained_repair(db, &accepted).is_ok())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    dataset: String,
    source_schema: i32,
    apply_schema: i32,
    complete: bool,
    entries: Vec<RepairEntry>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RepairEntry {
    old_card: String,
    incident_attempt: i64,
    incident_play: i64,
    old: CardBasis,
    corrected_card: String,
    corrected: CardPublication,
    corrected_solver: String,
    corrected_answers: Vec<String>,
    destination: Option<CardBasis>,
    active: Option<ActiveRepairAttempt>,
    queue: RepairWork,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct CardBasis {
    content: AuthoredTacticRevision,
    publication: Option<CardPublication>,
    learning: Option<db::LearningSnapshot>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct RepairReceipt {
    entry: RepairEntry,
    destination_after: CardBasis,
}

fn card_basis(db: &Connection, id: &str) -> Result<Option<CardBasis>> {
    let Some(content) = catalog::authored_tactic_revision(db, id)? else {
        return Ok(None);
    };
    Ok(Some(CardBasis {
        content,
        publication: full_line_store::card_publication(db, id)?,
        learning: db::learning_snapshot(db, id)?,
    }))
}

fn tactic(name: &str, route: &Route) -> Result<TacticPlan> {
    catalog::prepare_tactic(TacticInput {
        name,
        route,
        answers: &route.moves[..1],
        source: None,
    })
}

fn capture_publication(card: &str, route: Route) -> CardPublication {
    CardPublication {
        puzzle: format!("capture:{card}"),
        version: PUBLISHED_VERSION.to_owned(),
        route,
    }
}

fn prepare(db: &Connection, incident: &Incident<'_>) -> Result<(RepairEntry, TacticPlan)> {
    let source = catalog::authored_tactic(db, incident.card)?;
    let original_route = incident.route();
    let original = tactic(&source.name, &original_route)?;
    let old =
        card_basis(db, incident.card)?.context("missing authored card or source facts changed")?;
    ensure!(
        source.source_url.is_none()
            && !old.content.retired
            && original.id() == incident.card
            && original.matches_authored(&old.content)?
            && old.publication.as_ref()
                == Some(&capture_publication(incident.card, original_route.clone())),
        "original catalog or published content differs from the confirmed incident"
    );

    let start = chess::board_at(&original_route, 1)?;
    let corrected_route = chess::validate_solver_route(Route {
        fen: chess::fen(&start),
        moves: original_route.moves[1..].to_vec(),
    })?;
    ensure!(
        corrected_route.fen == incident.corrected_fen,
        "derived start differs from confirmed start"
    );
    let end = chess::board_at(&corrected_route, corrected_route.moves.len())?;
    ensure!(
        end.turn() != start.turn() || !end.is_checkmate(),
        "corrected route mates its solver"
    );
    if incident.card == MATE_REVERSAL[0].card {
        let mate = chess::parse_move(&start, &corrected_route.moves[0])?;
        ensure!(
            corrected_route.moves.len() == 1
                && end.is_checkmate()
                && start
                    .legal_moves()
                    .into_iter()
                    .filter(|movement| {
                        let mut resulting = start.clone();
                        resulting.play_unchecked(*movement);
                        resulting.is_checkmate()
                    })
                    .eq([mate]),
            "the correction is not a unique immediate mate"
        );
    }
    let corrected = tactic(&source.name, &corrected_route)?;
    ensure!(
        corrected.id() != incident.card,
        "correction retained the original identity"
    );
    let destination = card_basis(db, corrected.id())?;
    let publication = capture_publication(corrected.id(), corrected_route.clone());
    if let Some(existing) = &destination {
        ensure!(
            !existing.content.retired
                && corrected.matches_authored(&existing.content)?
                && existing
                    .publication
                    .as_ref()
                    .is_none_or(|published| *published == publication),
            "corrected identity is occupied by incompatible, replaced or retired content"
        );
    }
    let entry = RepairEntry {
        old_card: incident.card.to_owned(),
        incident_attempt: incident.attempt,
        incident_play: incident.play,
        old,
        corrected_card: corrected.id().to_owned(),
        corrected: publication,
        corrected_solver: chess::color_name(start.turn()).to_owned(),
        corrected_answers: corrected_route.moves[..1].to_vec(),
        destination,
        active: study_store::active_repair_attempt(db, incident.card)?,
        queue: queue_store::repair_work(db, incident.card)?,
    };
    Ok((entry, corrected))
}

#[derive(Debug)]
pub(crate) struct InvalidRepairReceipt;

impl std::fmt::Display for InvalidRepairReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Repair receipt is over limit or disagrees with its mapping")
    }
}

impl std::error::Error for InvalidRepairReceipt {}

fn receipt(db: &Connection, card: &str) -> Result<Option<RepairReceipt>> {
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT corrected_card,
                    CASE WHEN length(CAST(receipt AS BLOB))<=65536 THEN receipt END
             FROM captured_tactic_repairs WHERE old_card=?1",
            [card],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    row.map(|(corrected, encoded)| {
        let accepted: RepairReceipt =
            serde_json::from_str(encoded.as_deref().ok_or(InvalidRepairReceipt)?)?;
        ensure!(
            accepted.entry.old_card == card && accepted.entry.corrected_card == corrected,
            InvalidRepairReceipt
        );
        Ok(accepted)
    })
    .transpose()
}

pub(crate) fn dry_run(db: &mut Connection) -> Result<Manifest> {
    dry_run_targets(db, INCIDENT_SCHEMA, INCIDENTS)
}

pub(crate) fn dry_run_mate_reversal(db: &mut Connection) -> Result<Manifest> {
    dry_run_targets(db, MATE_REVERSAL_SCHEMA, MATE_REVERSAL)
}

fn dry_run_targets(
    db: &mut Connection,
    source_schema: i32,
    incidents: &[Incident<'_>],
) -> Result<Manifest> {
    let tx = db.transaction()?;
    let dataset = db::dataset(&tx)?;
    let schema = Database::version(&tx)?;
    ensure!(
        dataset == INCIDENT_DATASET,
        "repair targets a different Tempo dataset"
    );
    ensure!(
        (source_schema..=db::SCHEMA).contains(&schema),
        "unsupported repair source schema"
    );
    let mut entries = Vec::with_capacity(incidents.len());
    let mut complete = true;
    for incident in incidents {
        if schema >= RECEIPT_SCHEMA
            && let Some(accepted) = receipt(&tx, incident.card)?
        {
            check_retained_repair(&tx, &accepted)?;
            entries.push(accepted.entry);
            continue;
        }
        complete = false;
        let (entry, _) =
            prepare(&tx, incident).with_context(|| format!("preflight {}", incident.card))?;
        entries.push(entry);
    }
    Ok(Manifest {
        dataset,
        source_schema,
        apply_schema: db::SCHEMA,
        complete,
        entries,
    })
}

fn check_retained_repair(db: &Connection, receipt: &RepairReceipt) -> Result<()> {
    let entry = &receipt.entry;
    let mut old = card_basis(db, &entry.old_card)?.context("missing retired original")?;
    let mut destination =
        card_basis(db, &entry.corrected_card)?.context("missing corrected card")?;
    ensure!(
        old.content.retired,
        "the original repair target is active again"
    );
    old.content.retired = false;
    ensure!(
        old == entry.old,
        "retained original content or Learning changed"
    );
    // Normal learning can change after repair. Verify only the destination's
    // immutable content and its own live Catalog availability.
    destination.content.capture_order = receipt.destination_after.content.capture_order;
    ensure!(
        !destination.content.retired
            && destination.content == receipt.destination_after.content
            && destination.publication.as_ref() == Some(&entry.corrected),
        "corrected content or availability changed"
    );
    Ok(())
}

pub(crate) fn apply(db: &mut Connection, manifest: &Manifest) -> Result<Vec<RepairReceipt>> {
    let incidents = match manifest.source_schema {
        INCIDENT_SCHEMA => INCIDENTS,
        MATE_REVERSAL_SCHEMA => MATE_REVERSAL,
        _ => anyhow::bail!("Unsupported repair target set"),
    };
    ensure!(
        manifest.dataset == INCIDENT_DATASET
            && db::dataset(db)? == manifest.dataset
            && manifest.apply_schema == db::SCHEMA
            && Database::version(db)? == db::SCHEMA
            && manifest.entries.len() == incidents.len()
            && manifest
                .entries
                .iter()
                .zip(incidents)
                .all(|(entry, incident)| entry.old_card == incident.card),
        "repair manifest is for a different dataset, schema or target set"
    );
    let mut receipts = Vec::with_capacity(incidents.len());
    for (entry, incident) in manifest.entries.iter().zip(incidents) {
        let accepted = apply_one(db, incident, entry, &receipts)
            .with_context(|| format!("applying repair for {}", incident.card))?;
        receipts.push(accepted);
    }
    Ok(receipts)
}

fn apply_one(
    db: &mut Connection,
    incident: &Incident<'_>,
    entry: &RepairEntry,
    receipts: &[RepairReceipt],
) -> Result<RepairReceipt> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(accepted) = receipt(&tx, incident.card)? {
        ensure!(
            accepted.entry == *entry,
            "repair already committed under a different manifest entry"
        );
        return Ok(accepted);
    }
    let (mut current, plan) = prepare(&tx, incident)?;
    if entry.destination.is_none()
        && receipts.iter().any(|accepted| {
            accepted.entry.corrected_card == entry.corrected_card
                && current.destination.as_ref() == Some(&accepted.destination_after)
        })
    {
        // An earlier target in this manifest may have created this destination.
        current.destination = None;
    }
    ensure!(
        current == *entry,
        "catalog, Study or Queue preconditions changed; generate a new dry-run"
    );

    let previous = tx.total_changes();
    let corrected = catalog::apply_authored_tactic(&tx, &plan, None)?;
    tactic_capture::bind_solution(&tx, &corrected)?;
    tactic_capture::prioritize(&tx, &corrected.id)?;
    catalog::retire_authored_tactic(&tx, incident.card)?;
    queue_store::cancel(&tx, incident.card)?;
    study_store::close_repair_attempt(&tx, entry.active.as_ref())?;
    let destination_after =
        card_basis(&tx, &corrected.id)?.context("missing published destination")?;
    let accepted = RepairReceipt {
        entry: current,
        destination_after,
    };
    tx.execute(
        "INSERT INTO captured_tactic_repairs(old_card,corrected_card,receipt) VALUES (?1,?2,?3)",
        params![
            incident.card,
            corrected.id,
            serde_json::to_string(&accepted)?
        ],
    )?;
    ensure!(
        tx.total_changes() - previous <= MAX_ROW_EFFECTS,
        "repair exceeded its row-effect budget"
    );
    tx.commit()?;
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{full_line, review, study};

    fn publish(db: &mut Connection, route: &Route) -> Result<String> {
        let tx = db.transaction()?;
        let card = catalog::apply_authored_tactic(&tx, &tactic("Captured puzzle", route)?, None)?;
        tactic_capture::bind_solution(&tx, &card)?;
        tactic_capture::prioritize(&tx, &card.id)?;
        tx.commit()?;
        Ok(card.id)
    }

    fn seed(db: &mut Connection) -> Result<()> {
        db.execute("UPDATE metadata SET dataset=?1", [INCIDENT_DATASET])?;
        for incident in INCIDENTS {
            assert_eq!(publish(db, &incident.route())?, incident.card);
        }
        Ok(())
    }

    fn stage_study(db: &mut Connection, incident: &Incident<'_>) -> Result<study::Review> {
        let now = chrono::Utc::now().timestamp();
        while !queue_store::seed_batch(db)? {}
        crate::daily_store::prepare_test_day(db, now)?;
        db.execute(
            "INSERT INTO queue_pending(card_id,kind,availability,available_after,accepted_at,obligation)
             SELECT card_id,kind,availability_version,0,0,NULL FROM prepared_queue WHERE card_id=?1",
            [incident.card],
        )?;
        crate::daily_store::order::prepare_test(db, now)?;
        review::next_at(
            db,
            study::Next {
                after: None,
                dataset: None,
            },
            now,
        )?
        .context("expected issued study attempt")
    }

    // The production fixture exercises real issuance. Remove the disposable
    // order projection before handing the historical database to its old
    // server or running the forward migration under test.
    fn restore_predecessor_order_schema(db: &Connection) -> Result<()> {
        let triggers = db
            .prepare(
                "SELECT name FROM sqlite_schema WHERE type='trigger' AND name GLOB 'study_order_*'",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for trigger in triggers {
            ensure!(
                trigger
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            );
            db.execute_batch(&format!("DROP TRIGGER {trigger}"))?;
        }
        db.execute_batch(
            "DROP TABLE study_order_state; DROP TABLE study_order_entry;
             ALTER TABLE queue_issued DROP COLUMN obligation;
             ALTER TABLE cards DROP COLUMN title_after_answer;
             ALTER TABLE opening_session_run DROP COLUMN issued_repertoire_label;",
        )?;
        Ok(())
    }

    fn study_move(card: &study::Review, step: i64, played: &str) -> full_line::Move {
        let study::Activity::FullLine { puzzle, .. } = &card.activity else {
            panic!("expected a full-line study attempt")
        };
        full_line::Move {
            dataset: card.dataset.clone(),
            play: puzzle.play,
            step,
            played: Some(played.to_owned()),
        }
    }

    #[test]
    fn browser_repair_predecessor_fixture() -> Result<()> {
        let disposable = tempfile::tempdir()?;
        let path = std::env::var_os("TEMPO_REPAIR_BROWSER_FIXTURE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| disposable.path().join("study.sqlite3"));
        ensure!(!path.exists(), "browser fixture database already exists");
        let mut db = Database::predecessor(&path, INCIDENT_SCHEMA)?;
        db.execute_batch(include_str!("study_order.sql"))?;
        db.execute_batch(
            "ALTER TABLE cards ADD COLUMN title_after_answer INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE opening_session_run ADD COLUMN issued_repertoire_label TEXT;",
        )?;
        seed(&mut db)?;
        let old = &INCIDENTS[0];
        let active = stage_study(&mut db, old)?;
        let study::Activity::FullLine { puzzle, .. } = active.activity else {
            panic!("expected a real issued full-line puzzle fixture");
        };
        assert_eq!(puzzle.fen, old.fen);
        assert!(!dry_run(&mut db)?.complete);
        restore_predecessor_order_schema(&db)?;
        Ok(())
    }

    #[test]
    fn schema_37_upgrade_repair_and_replay_preserve_original_and_destination_history() -> Result<()>
    {
        let files = tempfile::tempdir()?;
        let path = files.path().join("study.sqlite3");
        let mut db = Database::predecessor(&path, INCIDENT_SCHEMA)?;
        db.execute_batch(include_str!("study_order.sql"))?;
        db.execute_batch(
            "ALTER TABLE cards ADD COLUMN title_after_answer INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE opening_session_run ADD COLUMN issued_repertoire_label TEXT;",
        )?;
        seed(&mut db)?;
        let old = &INCIDENTS[0];
        let already_learned = &INCIDENTS[1];
        let wrong_mate = &INCIDENTS[3];
        let destination_route = Route {
            fen: already_learned.corrected_fen.to_owned(),
            moves: already_learned.moves[1..]
                .iter()
                .map(ToString::to_string)
                .collect(),
        };
        let destination = publish(&mut db, &destination_route)?;
        let historical = stage_study(&mut db, wrong_mate)?;
        let mut original_grade = None;
        for step in [0, 2, 4] {
            let reply = review::move_full_line(
                &mut db,
                study_move(&historical, step, wrong_mate.moves[step as usize]),
                review::FullLineSurface::Study,
            )?;
            original_grade = Some(serde_json::to_value(reply)?);
        }
        let original_grade = original_grade.unwrap();
        assert_eq!(original_grade["result"]["rating"], "Good");
        study_store::issue(&db, None)?;
        let case = stage_study(&mut db, old)?;
        let accepted_move = review::move_full_line(
            &mut db,
            study_move(&case, 0, old.moves[0]),
            review::FullLineSurface::Study,
        )?;
        assert_eq!(accepted_move.view.step, 2);
        db.execute(
            "INSERT INTO learning VALUES (?1,1.2345678901234567,2.123456789012345,200,8000),
             (?2,1.6,3.8,100,9001)",
            (&destination, &already_learned.card),
        )?;
        db.execute(
            "INSERT INTO tactic_capture_receipts(command,fingerprint,card_id,reply) VALUES ('retained','fingerprint',?1,'{\"retained\":true}')",
            [old.card],
        )?;
        // Capture retirement really was forbidden on the source schema. The
        // failed statement rolls back its tactic and card projection writes.
        assert!(catalog::retire_authored_tactic(&db, old.card).is_err());
        let game_route = Route {
            fen: old.fen.to_owned(),
            moves: vec![old.moves[0].to_owned()],
        };
        let game = catalog::apply_tactic(
            &db,
            &catalog::prepare_tactic(TacticInput {
                name: "Game tactic",
                route: &game_route,
                answers: &game_route.moves,
                source: Some(("game-provenance", 2, "a7a6")),
            })?,
        )?;
        db.execute("UPDATE tactics SET retired=1 WHERE id=?1", [&game])?;
        let deck_before = queue_store::repair_work(&db, old.card)?;
        let manifest = dry_run(&mut db)?;
        assert!(!manifest.complete);
        // Marshal exactly as the operator does. The repaired destination may
        // have floating-point Learning written by a previous install.
        let manifest = serde_json::from_slice(&serde_json::to_vec(&manifest)?)?;
        restore_predecessor_order_schema(&db)?;
        drop(db);
        Database::migrate_games(&path)?;
        Database::migrate_games(&path)?;
        let mut db = Database::init(&path)?;
        assert_eq!(queue_store::repair_work(&db, old.card)?, deck_before);
        assert_ne!(
            db.query_row("SELECT retired FROM cards WHERE id=?1", [&game], |r| r
                .get::<_, i64>(0))?,
            0
        );
        let originals = INCIDENTS
            .iter()
            .map(|case| card_basis(&db, case.card))
            .collect::<Result<Vec<_>>>()?;
        let previous = db::learning_snapshot(&db, &destination)?;
        let receipts = apply(&mut db, &manifest)?;
        assert_eq!(receipts.len(), 4);
        for ((incident, original), receipt) in INCIDENTS.iter().zip(originals).zip(&receipts) {
            eprintln!(
                "{} {} -> {}",
                incident.attempt, incident.card, receipt.entry.corrected_card
            );
            let mut kept = card_basis(&db, incident.card)?.unwrap();
            assert!(kept.content.retired);
            kept.content.retired = false;
            assert_eq!(Some(kept), original);
            assert_eq!(receipt.entry.corrected.route.fen, incident.corrected_fen);
            assert_eq!(receipt.entry.corrected.route.moves, incident.moves[1..]);
            assert_eq!(
                receipt.destination_after.publication.as_ref(),
                Some(&receipt.entry.corrected)
            );
            if incident.card != already_learned.card {
                assert!(receipt.destination_after.learning.is_none());
            }
        }
        assert_eq!(db::learning_snapshot(&db, &destination)?, previous);
        assert_eq!(study_store::state(&db)?, None);
        let before_replay = db.total_changes();
        let historical_replay = review::move_full_line(
            &mut db,
            study_move(&historical, 4, wrong_mate.moves[4]),
            review::FullLineSurface::Study,
        )?;
        assert_eq!(serde_json::to_value(historical_replay)?, original_grade);
        let replayed = review::move_full_line(
            &mut db,
            study_move(&case, 0, old.moves[0]),
            review::FullLineSurface::Study,
        )?;
        assert_eq!(
            serde_json::to_value(replayed)?,
            serde_json::to_value(accepted_move)?
        );
        for error in [
            review::move_full_line(
                &mut db,
                study_move(&case, 2, old.moves[2]),
                review::FullLineSurface::Study,
            )
            .err()
            .expect("retired play must reject a new step"),
            review::answer(
                &mut db,
                study::AnswerIntentV1 {
                    attempt: case.attempt,
                    dataset: case.dataset.clone(),
                    action: study::AnswerAction::Reveal,
                },
            )
            .err()
            .expect("retired play must reject a legacy answer"),
        ] {
            assert!(matches!(
                error.downcast_ref(),
                Some(study::Conflict::Attempt)
            ));
        }
        assert_eq!(
            serde_json::to_value(apply(&mut db, &manifest)?)?,
            serde_json::to_value(&receipts)?
        );
        assert_eq!(db.total_changes(), before_replay);
        let complete = dry_run(&mut db)?;
        assert!(complete.complete);
        db.pragma_update(None, "user_version", 44)?;
        let retained = dry_run(&mut db)?;
        assert!(retained.complete);
        assert_eq!(retained.entries, complete.entries);
        db.pragma_update(None, "user_version", db::SCHEMA)?;
        let original_answers = serde_json::to_string(&receipts[1].entry.corrected_answers)?;
        db.execute(
            "UPDATE cards SET answers='[\"b1a3\"]' WHERE id=?1",
            [&destination],
        )?;
        assert!(dry_run(&mut db).is_err());
        db.execute(
            "UPDATE cards SET answers=?2 WHERE id=?1",
            params![destination, original_answers],
        )?;
        db.execute("UPDATE tactics SET retired=1 WHERE id=?1", [&destination])?;
        assert!(dry_run(&mut db).is_err());
        db.execute("UPDATE tactics SET retired=0 WHERE id=?1", [&destination])?;
        assert!(dry_run(&mut db)?.complete);
        let before_replay = db.total_changes();

        assert_eq!(
            serde_json::to_value(apply(&mut db, &complete)?)?,
            serde_json::to_value(receipts)?
        );
        let rejected = publish(&mut db, &old.route()).unwrap_err();
        assert!(rejected.is::<catalog::RetiredTactic>());
        assert_eq!(db.total_changes(), before_replay);
        assert_eq!(
            db.query_row(
                "SELECT reply FROM tactic_capture_receipts WHERE command='retained'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            r#"{"retained":true}"#
        );
        assert!(db.query_row(
            "SELECT result IS NULL FROM attempts WHERE id=?1",
            [case.attempt],
            |r| r.get::<_, bool>(0)
        )?);
        assert!(db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        Ok(())
    }

    #[test]
    fn changed_study_basis_or_failed_mapping_write_keeps_repair_atomic() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = Database::init(&files.path().join("study.sqlite3"))?;
        seed(&mut db)?;
        let first = &INCIDENTS[0];
        let card = stage_study(&mut db, first)?;
        let stale = dry_run(&mut db)?;
        review::move_full_line(
            &mut db,
            study_move(&card, 0, first.moves[0]),
            review::FullLineSurface::Study,
        )?;
        assert!(apply(&mut db, &stale).is_err());
        let manifest = dry_run(&mut db)?;
        db.execute_batch("CREATE TRIGGER fail_repair BEFORE INSERT ON captured_tactic_repairs BEGIN SELECT RAISE(ABORT,'test'); END;")?;
        assert!(apply(&mut db, &manifest).is_err());
        assert_eq!(manifest.entries, dry_run(&mut db)?.entries);
        db.execute_batch("DROP TRIGGER fail_repair;")?;
        assert_eq!(apply(&mut db, &manifest)?.len(), INCIDENTS.len());
        Ok(())
    }

    #[test]
    fn distinct_originals_can_converge_only_on_the_same_committed_destination() -> Result<()> {
        let files = tempfile::tempdir()?;
        let mut db = Database::init(&files.path().join("study.sqlite3"))?;
        seed(&mut db)?;
        let first = &INCIDENTS[0];
        let mut second = Incident {
            attempt: 5,
            play: 6,
            card: "",
            fen: "q3kbnr/6pp/1p6/1Np2b2/4PP2/8/PP1P3P/R1B1K1NR b KQk - 0 1",
            moves: &["f5h3", "b5c7", "e8d8", "c7a8"],
            corrected_fen: first.corrected_fen,
        };
        let second_id = publish(&mut db, &second.route())?;
        second.card = &second_id;
        let (one, _) = prepare(&db, first)?;
        let (two, _) = prepare(&db, &second)?;
        assert_eq!(one.corrected_card, two.corrected_card);
        assert!(one.destination.is_none() && two.destination.is_none());
        let prior = [apply_one(&mut db, first, &one, &[])?];
        assert!(apply_one(&mut db, &second, &two, &[]).is_err());
        let success = apply_one(&mut db, &second, &two, &prior)?;
        assert_eq!(success.destination_after, prior[0].destination_after);
        Ok(())
    }
}
