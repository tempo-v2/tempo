//! Catalog intake for verified short-mate findings from the game scanner.
use crate::{
    catalog, chess,
    full_line::{Branch, PublishedExercise},
    scanner::MateFinding,
    tactic_worker_protocol::{Root, Score, Side},
};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeMap;

pub(crate) fn upgrade(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(include_str!("game_mates.sql"))?;
    tx.execute(
        "INSERT INTO game_mate_audit(card)
         SELECT t.id FROM tactics t JOIN cards c ON c.id=t.id
         WHERE t.game_id IS NOT NULL AND t.retired=0 AND c.quarantined=0",
        [],
    )?;
    tx.execute(
        "UPDATE tactics SET retired=1 WHERE id IN (SELECT card FROM game_mate_audit)",
        [],
    )?;
    Ok(())
}

pub(crate) fn audit_plies(db: &Connection, game: &str) -> Result<BTreeMap<usize, bool>> {
    let mut query = db.prepare_cached(
        "SELECT t.game_ply,t.game_discovery FROM tactics t JOIN game_mate_audit a ON a.card=t.id
         WHERE t.game_id=?1 AND a.outcome IS NULL",
    )?;
    Ok(query
        .query_map([game], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn catalog_card(db: &Connection, game: &str, ply: usize) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT id FROM tactics WHERE game_id=?1 AND game_ply=?2",
            params![game, ply],
            |row| row.get(0),
        )
        .optional()?)
}

#[derive(PartialEq, Eq)]
pub(crate) enum MaterialClaim {
    Open,
    Held,
    AwaitingMateAudit,
    AwaitingCapture,
}

/// The accepted shortest-mate verdict is enough for Games review fencing.
pub(crate) fn has_accepted_mate(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_mate_findings WHERE game_id=?1 AND ply=?2)",
        params![game, ply],
        |row| row.get(0),
    )?)
}

pub(crate) fn material_claim(db: &Connection, game: &str, ply: usize) -> Result<MaterialClaim> {
    let hold: Option<String> = db.query_row(
        "SELECT CASE WHEN EXISTS(SELECT 1 FROM game_mate_findings WHERE game_id=?1 AND ply=?2)
           THEN 'held'
           ELSE (SELECT coalesce(a.outcome,'awaiting_mate_audit')
                 FROM tactics t JOIN game_mate_audit a ON a.card=t.id
                 WHERE t.game_id=?1 AND t.game_ply=?2
                   AND (a.outcome IS NULL OR a.outcome='awaiting_capture'))
         END",
        params![game, ply],
        |row| row.get(0),
    )?;
    Ok(match hold.as_deref() {
        Some("held") => MaterialClaim::Held,
        Some("awaiting_mate_audit") => MaterialClaim::AwaitingMateAudit,
        Some("awaiting_capture") => MaterialClaim::AwaitingCapture,
        None => MaterialClaim::Open,
        Some(_) => unreachable!(),
    })
}

/// A completed material audit can withdraw a card for lack of capture
/// evidence. Positive same-occurrence mate claims are checked separately.
pub(crate) fn material_audit_withdrew(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_mate_audit WHERE card=?1 AND outcome='withdrawn')",
        [card],
        |row| row.get(0),
    )?)
}

pub(crate) fn scored_mate(board: &Chess, roots: &[Root]) -> bool {
    let learner = match board.turn() {
        Color::White => Side::White,
        Color::Black => Side::Black,
    };
    roots
        .iter()
        .any(|root| matches!(root.score, Score::Mate {winner, ..} if winner == learner))
}

pub(crate) struct AuditCard {
    pub card: String,
    pub fen: String,
    pub position: String,
    pub played: String,
    pub fork: bool,
}

pub(crate) fn audit_card(db: &Connection, game: &str, ply: usize) -> Result<Option<AuditCard>> {
    Ok(db
        .query_row(
            "SELECT t.id,c.fen,c.position_id,c.played_move,t.game_discovery
         FROM tactics t JOIN game_mate_audit a ON a.card=t.id JOIN cards c ON c.id=t.id
         WHERE t.game_id=?1 AND t.game_ply=?2
           AND (a.outcome IS NULL OR a.outcome='awaiting_capture')",
            params![game, ply],
            |row| {
                Ok(AuditCard {
                    card: row.get(0)?,
                    fen: row.get(1)?,
                    position: row.get(2)?,
                    played: row.get(3)?,
                    fork: row.get(4)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn await_capture(tx: &Transaction<'_>, card: &str) -> Result<()> {
    tx.execute(
        "UPDATE game_mate_audit SET outcome='awaiting_capture' WHERE card=?1 AND outcome IS NULL",
        [card],
    )?;
    Ok(())
}

pub(crate) fn settle_material_audit(
    tx: &Transaction<'_>,
    card: &str,
    outcome: &str,
) -> Result<bool> {
    let settled = tx.execute(
        "UPDATE game_mate_audit SET outcome=?2
         WHERE card=?1 AND (outcome IS NULL OR outcome='awaiting_capture')",
        params![card, outcome],
    )?;
    Ok(settled == 1)
}

pub(super) fn retained_misses(
    db: &Connection,
    after: &(String, usize),
    through: &(String, usize),
) -> Result<Vec<(String, usize, String, u8)>> {
    let mut statement = db.prepare(
        "SELECT game_id,ply,position_id,distance FROM game_mate_findings
         WHERE outcome IN ('published','duplicate')
           AND (game_id,ply)>(?1,?2) AND (game_id,ply)<=(?3,?4)
         ORDER BY game_id,ply LIMIT 4",
    )?;
    Ok(statement.query_map(
        (&after.0, after.1, &through.0, through.1),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn publish_missed_review(tx: &Transaction<'_>, game: &str, finding: &MateFinding) -> Result<usize> {
    if !finding.covered && !finding.proof.accepts(&finding.played)
    {
        let route = finding.proof.routes.first().ok_or_else(|| anyhow::anyhow!("Mate finding has no route"))?;
        return crate::games::missed_tactics::publish(tx, crate::games::missed_tactics::Finding {
            game, ply: finding.ply, played: &finding.played, continuation: route,
            motif: if finding.proof.distance == 1 { "Mate in 1" } else { "Mate in 2" },
        }, crate::games::missed_tactics::Verdict::Mate);
    }
    Ok(0)
}

/// Whether the Catalog version at this card is an already proved short mate.
pub(crate) fn is_cataloged_mate(db: &Connection, card: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_mate_cards WHERE card=?1)",
        [card],
        |row| row.get(0),
    )?)
}

// A scored learner mate vetoes material credit. Only a proved short mate
// supplies a positive mate opportunity, regardless of acceptance order.
const SHORT_MATE_REVISION: i64 = 100;
const MATERIAL_MATE_VETO: i64 = SHORT_MATE_REVISION - 1;

fn record_opportunity(tx: &Transaction<'_>, game: &str, finding: &MateFinding) -> Result<()> {
    let accepted = finding.proof.accepts(&finding.played);
    let solution = if accepted {
        &finding.played
    } else {
        finding.proof.routes.first().and_then(|route| route.first())
            .ok_or_else(|| anyhow::anyhow!("Mate finding has no route"))?
    };
    use crate::games::trends::{Motif, Outcome, Verdict, record_live};
    record_live(tx, game, finding.ply, SHORT_MATE_REVISION, &finding.played, Some(Verdict {
        motif: Motif::Mate, outcome: if accepted { Outcome::Found } else { Outcome::Missed },
        solution,
    }))
}

pub(crate) fn publish(tx: &Transaction<'_>, game: &str, finding: &MateFinding) -> Result<usize> {
    let already_saved = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_mate_findings WHERE game_id=?1 AND ply=?2)",
        params![game, finding.ply],
        |row| row.get::<_, bool>(0),
    )?;
    let board = chess::position(&finding.fen)?;
    ensure!(
        chess::position_id(&board) == finding.position
            && chess::uci(chess::parse_move(&board, &finding.played)?) == finding.played
            && matches!(finding.proof.distance, 1 | 2),
        "Invalid archived mate finding"
    );
    if crate::db::Database::version(tx)? >= crate::db::SIMPLE_GAME_TACTICS_SCHEMA {
        publish_missed_review(tx, game, finding)?;
    }
    if already_saved {
        return Ok(0);
    }
    record_opportunity(tx, game, finding)?;
    let existing = catalog_card(tx, game, finding.ply)?;
    let mut card = None;
    let outcome = if finding.proof.accepts(&finding.played) {
        "played"
    } else if finding.covered {
        "covered"
    } else if let Some(shared) = tx
        .query_row(
            "SELECT card FROM game_mate_cards WHERE position_id=?1",
            [&finding.position],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        card = Some(shared);
        "duplicate"
    } else {
        let id = chess::id(&["game-puzzle-v1", game, &finding.ply.to_string()]);
        let routes = &finding.proof.routes;
        ensure!(!routes.is_empty(), "Mate finding has no solution");
        ensure!(
            routes
                .iter()
                .all(|moves| moves.len() == usize::from(finding.proof.distance) * 2 - 1),
            "Invalid mate distance"
        );
        let route = chess::Route {
            fen: finding.fen.clone(),
            moves: routes[0].clone(),
        };
        let branches = routes
            .iter()
            .map(|moves| Branch {
                moves: moves.clone(),
                endings: Vec::new(),
                checkmate_finish: true,
            })
            .collect();
        let exercise =
            PublishedExercise::from_source("exercise", &id, "short-mate-1".to_owned(), route)?
                .with_branches(branches)?;
        let label = if finding.proof.distance == 1 {
            "Mate in 1"
        } else {
            "Mate in 2"
        };
        let answers: Vec<_> = routes.iter().map(|route| route[0].clone()).collect();
        catalog::publish_game_discovery(
            tx,
            game,
            finding.ply,
            &finding.played,
            &exercise,
            &answers,
            label,
        )?;
        let day = crate::games::archived_source_day(tx, game)?;
        catalog::publish_game_puzzle_day(tx, &id, day)?;
        tx.execute(
            "INSERT INTO game_mate_cards(position_id,card,distance) VALUES (?1,?2,?3)",
            params![finding.position, id, finding.proof.distance],
        )?;
        card = Some(id);
        "published"
    };
    if let Some(existing) = existing {
        tx.execute(
            "UPDATE game_mate_audit SET outcome=?2
             WHERE card=?1 AND (outcome IS NULL OR outcome='awaiting_capture')",
            params![
                existing,
                if outcome == "published" {
                    "replaced"
                } else {
                    "withdrawn"
                }
            ],
        )?;
        if outcome != "published" {
            tx.execute(
                "UPDATE tactics SET retired=1 WHERE id=?1 AND retired=0",
                [&existing],
            )?;
        }
    }
    tx.execute(
        "INSERT INTO game_mate_findings(game_id,ply,position_id,distance,outcome,card)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            game,
            finding.ply,
            finding.position,
            finding.proof.distance,
            outcome,
            card
        ],
    )?;
    Ok(1)
}

pub(crate) fn has_material_mate(
    db: &Connection, game: &str, ply: usize, fen: &str, played: &str,
) -> Result<bool> {
    if crate::db::Database::version(db)? < crate::db::GAME_MATERIAL_VERDICT_SCHEMA {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_material_mate_facts
            WHERE game_id=?1 AND ply=?2 AND fen=?3 AND played=?4)",
        params![game, ply, fen, played],
        |row| row.get(0),
    )?)
}

pub(crate) fn accept_material_mate(
    tx: &Transaction<'_>, game: &str, ply: usize, fen: &str, played: &str,
) -> Result<()> {
    let inserted = tx.execute(
        "INSERT INTO game_material_mate_facts(game_id,ply,fen,played) VALUES(?1,?2,?3,?4)
         ON CONFLICT DO NOTHING",
        params![game, ply, fen, played],
    )?;
    if inserted != 0 {
        crate::games::trends::record_live(tx, game, ply, MATERIAL_MATE_VETO, played, None)?;
    }
    Ok(())
}

/// Claim one verified miss in the same transaction that links its exercise.
/// A retained occurrence may predate the Games finding ledger. Consult both
/// before retiring a later source, so the unique collection index never races.
pub(crate) fn claim_mate_source(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<bool> {
    let previous = crate::game_puzzles::mate_source(tx, game)?;
    if previous.is_some_and(|old| old < ply)
        || !crate::games::missed_tactics::eligible_mate(tx, game, ply)?
    {
        return Ok(false);
    }
    if let Some(later) = previous.filter(|old| *old > ply) {
        crate::game_tactic_publication::exclude_training(tx, game, later)?;
        tx.execute(
            "UPDATE game_mate_findings SET outcome='covered',card=NULL WHERE game_id=?1 AND ply=?2",
            params![game, later],
        )?;
    }
    Ok(true)
}

/// Accepted game observations are immutable. The earliest missed ply wins even
/// if an older sealed batch arrives after a later observation for the game.
pub(crate) fn publish_shared(tx: &Transaction<'_>, game: &str, finding: &MateFinding) -> Result<usize> {
    use crate::game_tactic_publication::{QualifiedGameTactic, publish_qualified_game_tactic};
    if has_accepted_mate(tx, game, finding.ply)? {
        return Ok(0);
    }
    let board = chess::position(&finding.fen)?;
    let proof = &finding.proof;
    ensure!(
        chess::position_id(&board) == finding.position
            && chess::uci(chess::parse_move(&board, &finding.played)?) == finding.played
            && matches!(proof.distance, 1 | 2)
            && !proof.routes.is_empty()
            && proof.routes.iter().all(|moves| moves.len() == usize::from(proof.distance) * 2 - 1),
        "Invalid archived mate finding"
    );
    record_opportunity(tx, game, finding)?;
    let predecessor_card = catalog_card(tx, game, finding.ply)?;
    let played = proof.accepts(&finding.played);
    let theme = if proof.distance == 1 { chess::PuzzleTheme::MateInOne } else { chess::PuzzleTheme::MateInTwo };
    let label = theme.label();
    let eligible = !played && claim_mate_source(tx, game, finding.ply)?;
    let (outcome, card) = if !eligible {
        crate::games::missed_tactics::withdraw_material_review(tx, game, finding.ply)?;
        crate::game_tactic_publication::exclude_material(tx, game, finding.ply)?;
        if !played {
            crate::games::missed_tactics::publish(tx, crate::games::missed_tactics::Finding {
                game, ply: finding.ply, played: &finding.played, motif: label,
                continuation: &proof.routes[0],
            }, crate::games::missed_tactics::Verdict::Mate)?;
        }
        (if played { "played" } else { "covered" }, None)
    } else {
        let day = crate::games::archived_source_day(tx, game)?;
        let existing: Option<String> = tx.query_row(
            "SELECT card FROM game_mate_cards WHERE position_id=?1", [&finding.position], |row| row.get(0),
        ).optional()?;
        let card = existing.clone().unwrap_or_else(|| chess::id(&["game-puzzle-v1", game, &finding.ply.to_string()]));
        let exercise = if existing.is_some() {
            crate::full_line_store::game_exercise_for_card(tx, &card)?.context("Missing deduplicated mate solution")?
        } else {
            let key = crate::full_line_store::current_game_exercise_key(tx, &card)?;
            let (namespace, id) = key.split_once(':').context("Invalid game exercise key")?;
            PublishedExercise::from_source(namespace, id, "short-mate-1".to_owned(), chess::Route {
                fen: finding.fen.clone(), moves: proof.routes[0].clone(),
            })?.with_branches(proof.routes.iter().map(|moves| Branch {
                moves: moves.clone(), endings: vec![], checkmate_finish: true,
            }).collect())?
        };
        crate::games::reconcile_material_review(tx, game, finding.ply, None, None)?;
        let collected = publish_qualified_game_tactic(tx, QualifiedGameTactic {
            game, ply: finding.ply, played: &finding.played, label, theme, day, exercise: &exercise,
            demonstration: &proof.routes[0], material_gain: None, verdict: crate::games::missed_tactics::Verdict::Mate, existing_study_card: existing.as_deref(),
        })?;
        ensure!(collected, "Mate proof and published exercise disagree");
        if existing.is_none() {
            tx.execute(
                "INSERT INTO game_mate_cards(position_id,card,distance) VALUES (?1,?2,?3)",
                params![finding.position, card, proof.distance],
            )?;
        } else {
            catalog::withdraw_game_material_at(tx, game, finding.ply)?;
        }
        let outcome = if existing.is_none() { "published" } else { "duplicate" };
        (outcome, Some(card))
    };
    if let Some(predecessor) = predecessor_card {
        let replaced = outcome == "published";
        settle_material_audit(tx, &predecessor, if replaced { "replaced" } else { "withdrawn" })?;
    }
    tx.execute(
        "INSERT INTO game_mate_findings(game_id,ply,position_id,distance,outcome,card)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![game, finding.ply, finding.position, proof.distance, outcome, card],
    )?;
    Ok(1)
}

pub(crate) fn record_reconciled_mate(
    tx: &Transaction<'_>, game: &str, ply: usize, missed: bool, eligible: bool,
    card: &str, exercise: &PublishedExercise,
) -> Result<()> {
    let position = chess::position_id(&chess::position(&exercise.route().fen)?);
    let (outcome, card) = if !missed {
        ("played", None)
    } else if !eligible {
        ("covered", None)
    } else {
        ("published", Some(card))
    };
    tx.execute(
        "INSERT INTO game_mate_findings(game_id,ply,position_id,distance,outcome,card)
         VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(game_id,ply) DO NOTHING",
        params![game, ply, position, exercise.route().moves.len().div_ceil(2), outcome, card],
    )?;
    Ok(())
}
