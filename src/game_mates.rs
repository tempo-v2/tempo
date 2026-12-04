//! Catalog intake for verified short-mate findings from the game scanner.
use crate::{
    catalog, chess,
    full_line::{Branch, PublishedExercise},
    scanner::MateFinding,
    tactic_worker_protocol::{Root, Score, Side},
};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeSet;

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

pub(crate) fn audit_plies(db: &Connection, game: &str) -> Result<BTreeSet<usize>> {
    let mut query = db.prepare_cached(
        "SELECT t.game_ply FROM tactics t JOIN game_mate_audit a ON a.card=t.id
         WHERE t.game_id=?1 AND a.outcome IS NULL",
    )?;
    Ok(query
        .query_map([game], |row| row.get(0))?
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

pub(crate) fn has_claim(db: &Connection, game: &str, ply: usize) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_mate_findings WHERE game_id=?1 AND ply=?2)
         OR EXISTS(SELECT 1 FROM tactics t JOIN game_mate_audit a ON a.card=t.id
                   WHERE t.game_id=?1 AND t.game_ply=?2 AND a.outcome IS NULL)",
        params![game, ply],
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

pub(crate) fn finish_material_audit(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    let saved = tx
        .query_row(
            "SELECT t.id,c.fen,c.played_move,t.game_discovery,f.best,f.scores
         FROM tactics t JOIN game_mate_audit a ON a.card=t.id JOIN cards c ON c.id=t.id
         LEFT JOIN lichess_cards l ON l.card=t.id
         LEFT JOIN game_tactic_feedback f ON f.card=t.id AND f.fen=c.fen
             AND f.version=coalesce(l.version,'') AND f.best=json_extract(c.answers,'$[0]')
         WHERE t.game_id=?1 AND t.game_ply=?2 AND a.outcome IS NULL",
            params![game, ply],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((card, fen, played, fork, best, scores)) = saved else {
        return Ok(());
    };
    let board = chess::position(&fen)?;
    let mut outcome = "withdrawn";
    if let Some((best, roots)) =
        best.zip(scores.and_then(|scores| serde_json::from_str::<Vec<Root>>(&scores).ok()))
        && !scored_mate(&board, &roots)
    {
        let played = chess::parse_move(&board, &played)?;
        if fork && chess::missed_captures(&board, played).contains(&best) {
            catalog::replace_game_fork_with_capture(tx, &card, ply, fen, best)?;
            outcome = "replaced";
        } else {
            outcome = "kept";
        }
        tx.execute("UPDATE tactics SET retired=0 WHERE id=?1", [&card])?;
    }
    tx.execute(
        "UPDATE game_mate_audit SET outcome=?2 WHERE card=?1 AND outcome IS NULL",
        params![card, outcome],
    )?;
    Ok(())
}

pub(crate) fn publish(tx: &Transaction<'_>, game: &str, finding: &MateFinding) -> Result<usize> {
    let already_saved = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_mate_findings WHERE game_id=?1 AND ply=?2)",
        params![game, finding.ply],
        |row| row.get::<_, bool>(0),
    )?;
    if already_saved {
        return Ok(0);
    }
    let board = chess::position(&finding.fen)?;
    ensure!(
        chess::position_id(&board) == finding.position
            && chess::uci(chess::parse_move(&board, &finding.played)?) == finding.played
            && matches!(finding.proof.distance, 1 | 2),
        "Invalid archived mate finding"
    );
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
        catalog::publish_game_mate(
            tx,
            game,
            finding.ply,
            &finding.played,
            &exercise,
            &answers,
            label,
        )?;
        tx.execute(
            "INSERT INTO game_mate_cards(position_id,card,distance) VALUES (?1,?2,?3)",
            params![finding.position, id, finding.proof.distance],
        )?;
        card = Some(id);
        "published"
    };
    if let Some(existing) = existing {
        tx.execute(
            "UPDATE game_mate_audit SET outcome=?2 WHERE card=?1 AND outcome IS NULL",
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
