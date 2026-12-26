//! Stopped, restartable reconciliation of accepted exercise versions.
use crate::{catalog, chess, full_line::PublishedExercise, full_line_store, game_puzzles, game_tactic_publication, games};
use anyhow::{Context, Result, ensure};
use pgn_reader::shakmaty::Position;
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior::Immediate, params,
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

const PAGE: usize = 32;

pub(crate) fn pending(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM game_tactic_reconciliation)",
        [],
        |r| r.get(0),
    )?)
}

pub(crate) fn finish(db: &mut Connection) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    while pending(db)? {
        ensure!(
            Instant::now() < deadline,
            "Game tactic reconciliation can be resumed with migrate-games"
        );
        db.progress_handler(1000, Some(move || Instant::now() >= deadline));
        let result = batch(db);
        db.progress_handler(0, None::<fn() -> bool>);
        result?;
    }
    Ok(())
}

fn batch(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(Immediate)?;
    let (game, ply): (String, i64) = tx.query_row(
        "SELECT game,ply FROM game_tactic_reconciliation WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut occurrences = BTreeSet::new();
    for sql in [
        "SELECT game_id,game_ply FROM tactics WHERE (game_id,game_ply)>(?1,?2)
         ORDER BY game_id,game_ply LIMIT ?3",
        "SELECT game,ply FROM game_puzzle_collection WHERE (game,ply)>(?1,?2)
         ORDER BY game,ply LIMIT ?3",
        "SELECT game_id,ply FROM missed_game_tactics WHERE (game_id,ply)>(?1,?2)
         ORDER BY game_id,ply LIMIT ?3",
        "SELECT game_id,ply FROM game_mate_findings WHERE (game_id,ply)>(?1,?2)
         ORDER BY game_id,ply LIMIT ?3",
    ] {
        let mut read = tx.prepare(sql)?;
        let rows = read.query_map(params![game, ply, PAGE], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?))
        })?;
        occurrences.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
    }
    let mut last = None;
    for (game, ply) in occurrences.into_iter().take(PAGE) {
        reconcile(&tx, &game, ply)?;
        last = Some((game, ply));
    }
    if let Some((game, ply)) = last {
        tx.execute(
            "UPDATE game_tactic_reconciliation SET game=?1,ply=?2 WHERE singleton=1",
            params![game, ply],
        )?;
    } else {
        tx.execute(
            "DELETE FROM game_tactic_reconciliation WHERE singleton=1",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn reconcile(tx: &Transaction<'_>, game: &str, ply: usize) -> Result<()> {
    let study: Option<(String, String, String, String, bool)> = tx
        .query_row(
            "SELECT t.id,t.name,c.fen,coalesce(c.played_move,''),t.retired OR c.quarantined
         FROM tactics t JOIN cards c ON c.id=t.id WHERE t.game_id=?1 AND t.game_ply=?2",
            params![game, ply],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let collection: Option<(String, String, String, String, bool)> = tx.query_row(
        "SELECT puzzle,version,motif,played_day,mate FROM game_puzzle_collection WHERE game=?1 AND ply=?2",
        params![game, ply], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    ).optional()?;
    let shared_mate: Option<String> = tx.query_row(
        "SELECT g.card FROM game_mate_findings g JOIN tactics t ON t.id=g.card
         JOIN cards c ON c.id=t.id WHERE g.game_id=?1 AND g.ply=?2 AND t.retired=0 AND c.quarantined=0",
        params![game, ply], |r| r.get(0),
    ).optional()?;
    let mut linked = false;
    if let Some(card) = shared_mate {
        if let Some(exercise) = full_line_store::game_exercise_for_card(tx, &card)?
            && let Some(played) = archived_move(tx, game, ply, &exercise.route().fen)?
        {
            link(
                tx,
                game,
                ply,
                &played,
                if exercise.route().moves.len() == 1 {
                    "Mate in 1"
                } else {
                    "Mate in 2"
                },
                &exercise,
                true,
                None,
            )?;
            linked = true;
        }
    } else if let Some((puzzle, version, label, _, true)) = &collection
        && let Some((card, _, _, _, false)) = &study
        && !crate::game_mates::is_cataloged_mate(tx, card)?
        && let Some(saved) = full_line_store::game_exercise(tx, puzzle, version)?
        && let Some(played) = archived_move(tx, game, ply, &saved.route().fen)?
    {
        if !game_puzzles::missed(&saved, &played) || !games::missed_tactics::eligible_mate(tx, game, ply)? {
            return game_tactic_publication::exclude_training(tx, game, ply);
        }
        let key = full_line_store::current_game_exercise_key(tx, card)?;
        let (namespace, local) = key.split_once(':').context("Invalid game exercise key")?;
        let exercise = PublishedExercise::from_source(
            namespace,
            local,
            chess::id(&["retained-mate", version]),
            saved.route().clone(),
        )?
        .with_branches(saved.branches().to_vec())?;
        let position = chess::position_id(&chess::position(&exercise.route().fen)?);
        let duplicate: Option<String> = tx
            .query_row(
                "SELECT card FROM game_mate_cards WHERE position_id=?1",
                [&position],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(canonical) = duplicate {
            let exercise = full_line_store::game_exercise_for_card(tx, &canonical)?
                .context("Missing saved mate exercise")?;
            catalog::withdraw_game_material_at(tx, game, ply)?;
            link(tx, game, ply, &played, label, &exercise, true, None)?;
        } else {
            let answers = exercise
                .branches()
                .iter()
                .map(|branch| branch.moves[0].clone())
                .collect::<Vec<_>>();
            catalog::publish_game_discovery(tx, game, ply, &played, &exercise, &answers, label)?;
            tx.execute(
                "INSERT INTO game_mate_cards VALUES(?1,?2,?3)",
                params![position, card, exercise.route().moves.len().div_ceil(2)],
            )?;
            link(tx, game, ply, &played, label, &exercise, true, None)?;
        }
        linked = true;
    } else if let Some((card, label, fen, played, false)) = &study {
        let mate = crate::game_mates::is_cataloged_mate(tx, card)?;
        let exercise = match full_line_store::game_exercise_for_card(tx, card)? {
            Some(exercise) if !exercise.branches().is_empty() => Some((exercise, None)),
            Some(_) => None,
            None => legacy_capture(tx, game, ply, card, fen, played)?
                .map(|(exercise, theme)| (exercise, Some(theme))),
        };
        if let Some((exercise, theme)) = exercise {
            let played = if played.is_empty() {
                archived_move(tx, game, ply, &exercise.route().fen)?.unwrap_or_default()
            } else {
                played.to_owned()
            };
            let label = if exercise.branches().iter().all(|b| b.moves.len() == 1) && !mate {
                collection
                    .as_ref()
                    .map_or(label.as_str(), |saved| saved.2.as_str())
            } else {
                label
            };
            if !played.is_empty() {
                link(tx, game, ply, &played, label, &exercise, mate, theme)?;
                linked = true;
            }
        }
    } else if study.is_none()
        && let Some((puzzle, version, label, _, mate)) = &collection
        && let Some(exercise) = full_line_store::game_exercise(tx, puzzle, version)?
        && let Some(played) = archived_move(tx, game, ply, &exercise.route().fen)?
    {
        if !game_puzzles::missed(&exercise, &played)
            || (*mate && !games::missed_tactics::eligible_mate(tx, game, ply)?)
        {
            return game_tactic_publication::exclude_training(tx, game, ply);
        }
        let board = chess::position(&exercise.route().fen)?;
        let position = chess::position_id(&board);
        let duplicate: Option<String> = if *mate {
            tx.query_row(
                "SELECT card FROM game_mate_cards WHERE position_id=?1",
                [&position],
                |r| r.get(0),
            )
            .optional()?
        } else {
            None
        };
        if let Some(card) = duplicate {
            let exercise = full_line_store::game_exercise_for_card(tx, &card)?
                .context("Missing saved mate exercise")?;
            link(tx, game, ply, &played, label, &exercise, true, None)?;
        } else {
            let answers = exercise
                .branches()
                .iter()
                .map(|branch| branch.moves[0].clone())
                .collect::<Vec<_>>();
            catalog::publish_game_discovery(tx, game, ply, &played, &exercise, &answers, label)?;
            let card = chess::id(&["game-puzzle-v1", game, &ply.to_string()]);
            catalog::publish_game_puzzle_day(tx, &card, games::archived_source_day(tx, game)?)?;
            if *mate {
                tx.execute(
                    "INSERT INTO game_mate_cards VALUES(?1,?2,?3)",
                    params![position, card, exercise.route().moves.len().div_ceil(2)],
                )?;
            }
            link(tx, game, ply, &played, label, &exercise, *mate, None)?;
        }
        linked = true;
    }
    if !linked {
        tx.execute("INSERT INTO archived_game_puzzle_membership
            SELECT game,ply,puzzle,version,played_day,0,motif,mate,first_piece,verified_motif
            FROM game_puzzle_collection WHERE game=?1 AND ply=?2", params![game, ply])?;
        // A retained review without a usable training address is still a valid
        // Games observation. Detach only the optional exercise reference.
        game_tactic_publication::exclude_training(tx, game, ply)?;
    }
    Ok(())
}

fn archived_move(db: &Connection, game: &str, ply: usize, fen: &str) -> Result<Option<String>> {
    let (line, learner) = match games::book_game(db, game) {
        Ok(game) => game,
        Err(error) if matches!(error.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::QueryReturnedNoRows)) =>
            return Ok(None),
        Err(error) => return Err(error),
    };
    let route = line.route();
    let Some(movement) = route.moves.get(ply) else { return Ok(None); };
    let Ok(board) = chess::board_at(&route, ply) else { return Ok(None); };
    let issued = chess::position(fen)?;
    if board.turn() != learner || chess::position_id(&board) != chess::position_id(&issued) {
        return Ok(None);
    }
    Ok(chess::parse_move(&board, movement).ok().map(chess::uci).filter(|uci| uci == movement))
}

fn legacy_capture(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    card: &str,
    fen: &str,
    played: &str,
) -> Result<Option<(PublishedExercise, chess::PuzzleTheme)>> {
    let Some(catalog::GameMaterialRecipe { branches, theme, .. }) = catalog::game_material_recipe(tx, game, ply, fen, played)? else {
        return Ok(None);
    };
    let Some(first) = branches.first() else {
        return Ok(None);
    };
    let version = chess::id(&["reconciled-capture", &serde_json::to_string(&branches)?]);
    let exercise = PublishedExercise::from_source(
        "exercise",
        card,
        version,
        chess::Route {
            fen: fen.to_owned(),
            moves: first.moves.clone(),
        },
    )?
    .with_branches(branches)?;
    full_line_store::bind_existing_card(tx, &exercise, card)?;
    crate::game_tactic_feedback::bind_saved_capture_feedback(tx, card, &exercise)?;
    Ok(Some((exercise, theme)))
}

fn link(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    played: &str,
    label: &str,
    exercise: &PublishedExercise,
    mate: bool,
    material_theme: Option<chess::PuzzleTheme>,
) -> Result<()> {
    let card = full_line_store::game_study_card(tx, exercise.key())?
        .filter(|(_, version)| version == exercise.version())
        .map(|(card, _)| card);
    if mate && let Some(card) = &card {
        crate::game_mates::record_reconciled_mate(tx, game, ply, played, card, exercise)?;
    }
    if !game_puzzles::missed(exercise, played)
        || (mate && !games::missed_tactics::eligible_mate(tx, game, ply)?)
    {
        return if mate {
            game_tactic_publication::exclude_training(tx, game, ply)
        } else {
            game_tactic_publication::exclude_material(tx, game, ply)
        };
    }
    let day = games::archived_source_day(tx, game)?;
    if let Some(card) = card {
        catalog::extend_game_puzzle_recency(tx, &card, day)?;
    }
    let theme = mate.then(|| if exercise.route().moves.len() == 1 {
        chess::PuzzleTheme::MateInOne
    } else {
        chess::PuzzleTheme::MateInTwo
    }).or(material_theme);
    game_puzzles::link_exercise(tx, game, ply, day, label, theme, played, exercise, mate)?;
    games::missed_tactics::project_saved_exercise(tx, game, ply, played, label, exercise, mate)
}

/// Retained publishers that already accepted a Study card join its issued
/// recipe to the same projections, without reading Runner state.
pub(crate) fn link_accepted_study(
    tx: &Transaction<'_>,
    game: &str,
    ply: usize,
    fen: &str,
    played: &str,
) -> Result<()> {
    let card = chess::id(&["game-puzzle-v1", game, &ply.to_string()]);
    let recipe = catalog::game_material_recipe(tx, game, ply, fen, played)?;
    let Some(catalog::GameMaterialRecipe { label, theme, .. }) = recipe else {
        return Ok(());
    };
    let exercise = match full_line_store::game_exercise_for_card(tx, &card)? {
        Some(exercise) => {
            if matches!(theme, chess::PuzzleTheme::HangingPiece) {
                crate::game_tactic_feedback::bind_saved_capture_feedback(tx, &card, &exercise)?;
            }
            Some(exercise)
        }
        None => legacy_capture(tx, game, ply, &card, fen, played)?.map(|(exercise, _)| exercise),
    };
    if let Some(exercise) = exercise {
        if !game_puzzles::missed(&exercise, played) {
            return game_tactic_publication::exclude_material(tx, game, ply);
        }
        let theme = (!matches!(theme, chess::PuzzleTheme::Unclassified)).then_some(theme);
        let day = games::archived_source_day(tx, game)?;
        catalog::extend_game_puzzle_recency(tx, &card, day)?;
        game_puzzles::link_exercise(tx, game, ply, day, &label, theme, played, &exercise, false)?;
        games::missed_tactics::project_retained_material(tx, game, ply, played, &label, &exercise)?;
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_reconciliation_preserves_analysis_without_a_training_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = crate::db::Database::init(&dir.path().join("analysis-only.sqlite3"))?;
        let tx = db.transaction()?;
        let game = "later-miss";
        games::test_puzzle_game(&tx, game, None)?;
        games::missed_tactics::publish(&tx, games::missed_tactics::Finding {
            game, ply: 2, played: "d6c6", motif: "Mate in 2",
            continuation: &["c5f5".into(), "e8d8".into(), "f5f8".into()],
        }, games::missed_tactics::Verdict::Mate)?;
        reconcile(&tx, game, 2)?;
        assert!(!game_puzzles::has_occurrence(&tx, game, 2)?);
        assert_eq!(tx.query_row("SELECT movement FROM missed_game_tactics WHERE game_id=?1 AND ply=2",
            [game], |r| r.get::<_, String>(0))?, "c5f5");
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn stopped_and_retained_capture_linking_preserve_catalog_theme() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("retained-theme.sqlite3");
        let fen = "4k3/8/8/n7/8/8/8/R3K3 w - - 0 1";
        let admit_legacy = |db: &mut Connection, san: &str, played: &str| -> Result<String> {
            let pgn = format!("[White \"Learner\"]\n[Black \"Other\"]\n[UTCDate \"2025.12.01\"]\n[SetUp \"1\"]\n[FEN \"{fen}\"]\n\n1. {san} 1/2-1/2");
            let archived = games::archive_game(chess::parse_pgn(&pgn, false, 1)?.remove(0)?, "Learner")?;
            let games::Acceptance::Added(game) = games::accept_game(db, &archived)? else {
                anyhow::bail!("Expected a distinct game occurrence");
            };
            let tx = db.transaction()?;
            assert!(matches!(catalog::qualify_game_tactic(&tx, &game, 0, fen, played, Some(&["a1a5".into()]))?,
                catalog::GameTacticQualification::Published));
            tx.commit()?;
            Ok(game)
        };
        let mut db = crate::db::Database::predecessor(&path, 97)?;
        let stopped = admit_legacy(&mut db, "Ke2", "e1e2")?;
        assert!(!game_puzzles::has_occurrence(&db, &stopped, 0)?);
        drop(db);
        crate::db::Database::migrate_games(&path)?;
        let mut db = crate::db::Database::init(&path)?;
        let retained = admit_legacy(&mut db, "Kf1", "e1f1")?;
        let tx = db.transaction()?;
        link_accepted_study(&tx, &retained, 0, fen, "e1f1")?;
        tx.commit()?;
        let dataset = crate::db::dataset(&db)?;
        let page = game_puzzles::browse(&mut db, serde_json::from_value(serde_json::json!({
            "dataset": dataset, "motif": "Hanging piece", "piece": "rook",
        }))?)?;
        let rows = serde_json::to_value(page)?;
        let games = rows["rows"].as_array().unwrap().iter().map(|row| row["game"].as_str().unwrap()).collect::<BTreeSet<_>>();
        assert_eq!(games, BTreeSet::from([stopped.as_str(), retained.as_str()]));
        Ok(())
    }

    #[test]
    fn retained_archive_move_requires_the_issued_position() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::db::Database::init(&dir.path().join("wrong-prefix.sqlite3"))?;
        let pgn = r#"[White "Opponent"]
[Black "Learner"]

1. d4 e5 1/2-1/2"#;
        let game = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Learner")?;
        games::accept_game(&db, &game)?;
        let after = |first| -> Result<String> {
            let board = pgn_reader::shakmaty::Chess::default();
            let movement = chess::parse_move(&board, first)?;
            Ok(chess::fen(&board.play(movement)?))
        };
        let correct = after("d2d4")?;
        let wrong = after("e2e4")?;
        assert!(chess::parse_move(&chess::position(&wrong)?, "e7e5").is_ok());
        assert_eq!(archived_move(&db, &game.game.id, 1, &correct)?.as_deref(), Some("e7e5"));
        assert_eq!(archived_move(&db, &game.game.id, 1, &wrong)?, None);
        Ok(())
    }
}
