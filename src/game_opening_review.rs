//! A game review observes the first departure from one selected repertoire.
use crate::{catalog, chess, db, game_feedback::Pair, games, optional_read::Unavailable};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Color, Position, san::SanPlus};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Serialize)]
pub struct Review {
    #[serde(flatten)]
    pair: Pair,
    basis: String,
    #[serde(flatten)]
    result: Outcome,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome {
    Unchanged,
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

#[derive(Default, Deserialize)]
pub struct Query {
    known_basis: Option<String>,
}

pub fn read(
    db: &mut Connection,
    pair: Pair,
    query: Query,
    stopped: &dyn Fn() -> bool,
) -> Result<Review> {
    ensure!(
        pair.game.len() <= 128
            && pair.repertoire.len() <= 128
            && query
                .known_basis
                .as_ref()
                .is_none_or(|basis| basis.len() == 64),
        "Invalid review address or basis"
    );
    let snapshot = db.transaction()?;
    let color = games::learner_color(&snapshot, &pair.game)?;
    let revision = catalog::game_review_revision(&snapshot, &pair.repertoire, &color)?;
    let basis = chess::id(&[
        "games-opening-review-v1",
        &db::dataset(&snapshot)?,
        &pair.game,
        &pair.repertoire,
        &revision.to_string(),
    ]);
    if query.known_basis.as_ref() == Some(&basis) {
        return Ok(Review {
            pair,
            basis,
            result: Outcome::Unchanged,
        });
    }
    let (game, _) = games::book_game(&snapshot, &pair.game)?;
    let start = chess::position(game.start())?;
    let root = chess::position_id(&start);
    let moves: Vec<_> = game.moves().collect();
    let mut matched = None;
    let mut next = BTreeSet::new();
    let complete =
        catalog::visit_game_review_routes(&snapshot, &pair.repertoire, &color, stopped, |route| {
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
    Ok(Review {
        pair,
        basis,
        result,
    })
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
        let check = |repertoire: &str, known_basis: Option<String>| -> Result<Value> {
            let mut reader = Database::read(&path)?;
            let allow_routes = known_basis.is_none();
            reader.authorizer(Some(move |context: AuthContext<'_>| match context.action {
                AuthAction::Read {
                    table_name: "games",
                    column_name: "game_ir",
                }
                | AuthAction::Read {
                    table_name: "openings" | "opening_catalog_line" | "opening_catalog_head",
                    ..
                } if !allow_routes => Authorization::Deny,
                AuthAction::Read {
                    table_name: "games",
                    column_name: "game_ir",
                } => Authorization::Allow,
                AuthAction::Read {
                    table_name: "games",
                    column_name: "id" | "learner_color",
                }
                | AuthAction::Read {
                    table_name: "metadata",
                    column_name: "dataset",
                }
                | AuthAction::Read {
                    table_name: "opening_line_revision",
                    column_name: "repertoire" | "revision",
                }
                | AuthAction::Read {
                    table_name: "repertoire_choices",
                    column_name: "repertoire_id" | "color",
                }
                | AuthAction::Read {
                    table_name: "openings",
                    column_name: "route" | "canonical_route" | "id",
                }
                | AuthAction::Read {
                    table_name: "opening_catalog_line",
                    column_name: "line" | "repertoire" | "color" | "generation",
                }
                | AuthAction::Read {
                    table_name: "opening_catalog_head",
                    column_name: "repertoire" | "color" | "generation",
                }
                | AuthAction::Select
                | AuthAction::Transaction { .. }
                | AuthAction::Function {
                    function_name: "length" | "coalesce",
                } => Authorization::Allow,
                _ => Authorization::Deny,
            }));
            let view = read(
                &mut reader,
                Pair {
                    game: game.clone(),
                    repertoire: repertoire.into(),
                },
                Query { known_basis },
                &|| false,
            )?;
            assert_eq!(reader.total_changes(), 0);
            Ok(serde_json::to_value(view)?)
        };
        let first = check(&repertoire, None)?;
        let basis = first["basis"].as_str().unwrap().to_owned();
        let expected = json!({
            "game": game, "repertoire": repertoire, "basis": basis, "outcome": "departure",
            "ply": 3, "move_number": 2, "color": "black", "played": "Nf6", "prepared": ["Nc6"]
        });
        assert_eq!(first, expected);
        assert_eq!(check(&other_root, None)?["outcome"], "no_matching_line");
        writer.execute(
            "UPDATE openings SET name='Display title changed' WHERE repertoire_id=?1",
            [&repertoire],
        )?;
        assert_eq!(check(&repertoire, None)?, expected);
        assert_eq!(check(&repertoire, Some(basis))?["outcome"], "unchanged");
        Ok(())
    }
}
