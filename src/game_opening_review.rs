//! A game review observes the first departure from one selected repertoire.
use crate::{catalog, chess, game_feedback::Pair, games, optional_read::Unavailable};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Color, Position, san::SanPlus};
use rusqlite::Connection;
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
pub struct Review {
    #[serde(flatten)]
    pair: Pair,
    #[serde(flatten)]
    result: Outcome,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome {
    NoMatchingLine,
    Followed,
    Departure {
        ply: usize,
        move_number: u32,
        color: &'static str,
        played: String,
        prepared: Vec<String>,
    },
}

pub fn read(db: &mut Connection, pair: Pair, stopped: &dyn Fn() -> bool) -> Result<Review> {
    ensure!(
        pair.game.len() <= 128 && pair.repertoire.len() <= 128,
        "Invalid review address"
    );
    let snapshot = db.transaction()?;
    let (game, learner) = games::book_game(&snapshot, &pair.game)?;
    let color = chess::color_name(learner);
    let start = chess::position(game.start())?;
    let root = chess::position_id(&start);
    let moves: Vec<_> = game.moves().collect();
    let mut matched = None;
    let mut next = BTreeSet::new();
    let complete =
        catalog::visit_game_review_routes(&snapshot, &pair.repertoire, color, stopped, |route| {
            if chess::position_id(&chess::position(&route.fen)?) != root {
                return Ok(());
            }
            let prefix = moves
                .iter()
                .zip(&route.moves)
                .take_while(|(a, b)| a == b)
                .count();
            if matched.is_none_or(|prior| prefix > prior) {
                matched = Some(prefix);
                next.clear();
            }
            if matched == Some(prefix)
                && let Some(continuation) = route.moves.get(prefix)
            {
                next.insert(continuation.clone());
            }
            Ok(())
        })?;
    ensure!(complete, Unavailable);
    let result = match matched {
        None => Outcome::NoMatchingLine,
        Some(ply) if next.is_empty() || ply == moves.len() => Outcome::Followed,
        Some(ply) => departure(start, &moves, ply, next, stopped)?,
    };
    Ok(Review { pair, result })
}

fn departure(
    mut board: pgn_reader::shakmaty::Chess,
    moves: &[String],
    ply: usize,
    next: BTreeSet<String>,
    stopped: &dyn Fn() -> bool,
) -> Result<Outcome> {
    for played in &moves[..ply] {
        ensure!(!stopped(), Unavailable);
        let movement = chess::parse_move(&board, played)?;
        board.play_unchecked(movement);
    }
    let san = |uci: &str| -> Result<String> {
        ensure!(!stopped(), Unavailable);
        let movement = chess::parse_move(&board, uci)?;
        Ok(SanPlus::from_move(board.clone(), movement).to_string())
    };
    let color: Color = board.turn();
    Ok(Outcome::Departure {
        ply,
        move_number: board.fullmoves().get(),
        color: chess::color_name(color),
        played: san(&moves[ply])?,
        prepared: next.iter().map(|uci| san(uci)).collect::<Result<_>>()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use serde_json::{Value, json};

    #[test]
    fn review_reads_only_the_addressed_game_and_live_authored_routes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("review.sqlite");
        let writer = Database::init(&path)?;
        let opening = |fen: &str, moves: &[&str]| catalog::OpeningInput {
            name: "Test book".into(),
            color: "white".into(),
            route: chess::Route {
                fen: fen.into(),
                moves: moves.iter().map(|move_| (*move_).into()).collect(),
            },
            start_at: 0,
        };
        let repertoire = catalog::save_opening(
            &writer,
            &opening("", &["e2e4", "e7e5", "g1f3", "b8c6", "f1c4"]),
            None,
        )?;
        let other_root = catalog::save_opening(
            &writer,
            &opening(
                "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2",
                &["g1f3", "b8c6", "f1c4"],
            ),
            None,
        )?;
        let pgn = "[White \"Alex\"]\n[Black \"Riley\"]\n[Result \"1/2-1/2\"]\n\n1. e4 e5 2. Nf3 Nf6 3. Nxe5 1/2-1/2";
        let candidate = games::archive_game(chess::parse_pgn(pgn, false, 1)?.remove(0)?, "Alex")?;
        let games::Acceptance::Added(game) = games::accept_game(&writer, &candidate)? else {
            anyhow::bail!("expected a new archived game");
        };
        let check = |repertoire: &str| -> Result<Value> {
            let mut reader = Database::read(&path)?;
            reader.authorizer(Some(|context: AuthContext<'_>| match context.action {
                AuthAction::Read { table_name: "games", column_name: "id" | "game_ir" | "learner_color" }
                | AuthAction::Read { table_name: "repertoire_choices", column_name: "repertoire_id" | "color" }
                | AuthAction::Read { table_name: "openings", column_name: "route" | "canonical_route" | "archived" | "alias_of" | "id" | "repertoire_id" | "color" | "name" | "start_at" }
                | AuthAction::Read { table_name: "authored_openings", column_name: "route" | "id" | "repertoire_id" | "color" }
                | AuthAction::Select | AuthAction::Transaction { .. }
                | AuthAction::Function { function_name: "length" | "coalesce" } => Authorization::Allow,
                _ => Authorization::Deny,
            }));
            let view = read(
                &mut reader,
                Pair {
                    game: game.clone(),
                    repertoire: repertoire.into(),
                },
                &|| false,
            )?;
            assert_eq!(reader.total_changes(), 0);
            Ok(serde_json::to_value(view)?)
        };
        let expected = json!({
            "game": game, "repertoire": repertoire, "outcome": "departure",
            "ply": 3, "move_number": 2, "color": "black", "played": "Nf6", "prepared": ["Nc6"]
        });
        assert_eq!(check(&repertoire)?, expected);
        assert_eq!(check(&other_root)?["outcome"], "no_matching_line");
        writer.execute(
            "UPDATE openings SET name='Display title changed' WHERE repertoire_id=?1",
            [&repertoire],
        )?;
        assert_eq!(check(&repertoire)?, expected);
        Ok(())
    }
}
