//! A game review observes the first departure from one selected repertoire.
use crate::{catalog, chess, db, game_feedback::Pair, games, optional_read::Unavailable};
use anyhow::{Result, ensure};
use pgn_reader::shakmaty::{Chess, Color, Position, san::SanPlus};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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

#[derive(Deserialize)]
pub struct Query {
    dataset: String,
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
    db::check_dataset(&snapshot, &query.dataset)?;
    let color = games::learner_color(&snapshot, &pair.game)?;
    let revision = catalog::game_review_revision(&snapshot, &pair.repertoire, &color)?;
    let basis = chess::id(&[
        "games-opening-review-v1",
        &query.dataset,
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
    let (game, learner) = games::book_game(&snapshot, &pair.game)?;
    let book = PatternBook::capture(&snapshot, &pair.repertoire, &color, stopped)?;
    let result = match book.observe(&game, learner, stopped)? {
        BookOutcome::Unmatched => Outcome::NoMatchingLine,
        BookOutcome::Followed => Outcome::Followed,
        BookOutcome::Observed(found) if found.kind == "extension" => Outcome::Followed,
        BookOutcome::Observed(found) => Outcome::Departure {
            ply: found.observed_ply,
            move_number: found.move_number,
            color: found.played_color,
            played: found.played_san,
            prepared: found.expected_san,
        },
    };
    Ok(Review {
        pair,
        basis,
        result,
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
        let writer = Database::predecessor(&path, 76)?;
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
        let dataset = db::dataset(&writer)?;
        let check = |repertoire: &str, known_basis: Option<String>, allow_routes: bool| -> Result<Value> {
            let mut reader = Database::read(&path)?;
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
                    column_name: "canonical_route" | "id",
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
                    function_name: "length" | "octet_length" | "coalesce",
                } => Authorization::Allow,
                _ => Authorization::Deny,
            }));
            let view = read(
                &mut reader,
                Pair {
                    game: game.clone(),
                    repertoire: repertoire.into(),
                },
                Query {
                    dataset: dataset.clone(),
                    known_basis,
                },
                &|| false,
            )?;
            assert_eq!(reader.total_changes(), 0);
            Ok(serde_json::to_value(view)?)
        };
        let first = check(&repertoire, None, true)?;
        let basis = first["basis"].as_str().unwrap().to_owned();
        let expected = json!({
            "game": game, "repertoire": repertoire, "basis": basis, "outcome": "departure",
            "ply": 3, "move_number": 2, "color": "black", "played": "Nf6", "prepared": ["Nc6"]
        });
        assert_eq!(first, expected);
        assert_eq!(check(&other_root, None, true)?["outcome"], "no_matching_line");
        writer.execute(
            "UPDATE openings SET name='Display title changed' WHERE repertoire_id=?1",
            [&repertoire],
        )?;
        assert_eq!(check(&repertoire, None, true)?, expected);
        assert_eq!(check(&repertoire, Some(basis.clone()), false)?["outcome"], "unchanged");
        let mut oversized: String = writer.query_row(
            "SELECT canonical_route FROM openings WHERE id=?1",
            [&repertoire],
            |row| row.get(0),
        )?;
        oversized.push_str(&" ".repeat(16 * 1024));
        for unavailable in [None, Some(oversized)] {
            writer.execute(
                "UPDATE openings SET canonical_route=?2 WHERE id=?1",
                (&repertoire, unavailable),
            )?;
            assert!(
                check(&repertoire, None, true)
                    .expect_err(
                        "missing or oversized published route must make the review unavailable"
                    )
                    .is::<Unavailable>()
            );
        }
        writer.execute(
            "UPDATE openings SET canonical_route=NULL WHERE id=?1",
            [&repertoire],
        )?;
        let healthy = check(&other_root, None, true)?;
        drop(writer);
        Database::migrate_games(&path)?;
        assert!(matches!(
            check(&repertoire, Some(basis), true),
            Err(error) if error.is::<Unavailable>()
        ));
        assert_eq!(check(&other_root, None, true)?, healthy);
        Ok(())
    }
}

/// A captured repertoire for background archive comparison. The interactive review
/// keeps its separate addressed budget and response contract.
#[derive(Default)]
pub(crate) struct PatternBook {
    roots: HashMap<String, usize>,
    nodes: Vec<PatternNode>,
}

#[derive(Default)]
struct PatternNode {
    edges: HashMap<String, usize>,
    authored_continuation: bool,
}

pub(crate) enum BookOutcome {
    Unmatched,
    Followed,
    Observed(OpeningObservation),
}

/// A prechecked publication fact for one learner position. An unresolved
/// authored conflict stops the walk without becoming an authoring gap.
pub(crate) enum CoverageReply<'a> {
    Missing,
    Authored(&'a str),
    Unresolved,
}

pub(crate) enum CoverageEncounter {
    OutsideScope,
    Reached,
    Gap {
        position: String,
        suffix: Vec<String>,
        traversed: Vec<String>,
    },
}

const ARCHIVE_ANCHOR_PLIES: usize = 20;

pub(crate) struct CoverageAnchor {
    position: String,
    learner: Color,
    remaining: u64,
}

impl CoverageAnchor {
    pub(crate) fn new(board: &Chess, learner: Color, horizon: u32) -> Result<Self> {
        ensure!(
            chess::within_learner_horizon(board, learner, horizon),
            Unavailable
        );
        let remaining = 2 * u64::from(horizon - board.fullmoves().get())
            + u64::from(learner == Color::Black)
            - u64::from(board.turn() == Color::Black);
        Ok(Self {
            position: chess::position_id(board),
            learner,
            remaining,
        })
    }
}

/// Follow actual opponent moves and only the published learner replies after
/// matching the canonical anchor within the archived opening prefix. The
/// authored clock determines how many plies remain through the last decision.
pub(crate) fn coverage_encounter<'a>(
    game: &crate::game_ir::Mainline,
    anchor: &CoverageAnchor,
    mut reply: impl FnMut(&str) -> CoverageReply<'a>,
    stopped: &dyn Fn() -> bool,
) -> Result<CoverageEncounter> {
    let mut board = chess::position(game.start())?;
    let mut search_plies = ARCHIVE_ANCHOR_PLIES;
    let mut remaining = None;
    let mut suffix = Vec::new();
    let mut traversed = Vec::new();
    let mut moves = game.moves();
    loop {
        ensure!(!stopped(), Unavailable);
        let position = chess::position_id(&board);
        if remaining.is_none() && position == anchor.position {
            remaining = Some(anchor.remaining);
        }
        if remaining.is_none() && search_plies == 0 {
            break;
        }
        let Some(played) = moves.next() else { break };
        if let Some(plies) = &mut remaining {
            if board.turn() == anchor.learner {
                match reply(&position) {
                    CoverageReply::Missing => {
                        return Ok(CoverageEncounter::Gap {
                            position,
                            suffix,
                            traversed,
                        });
                    }
                    CoverageReply::Authored(expected) if expected == played => {}
                    _ => break,
                }
            }
            if *plies == 0 {
                break;
            }
            *plies -= 1;
            suffix.push(played.clone());
            traversed.push(position);
        } else {
            search_plies -= 1;
        }
        board.play_unchecked(chess::parse_move(&board, &played)?);
    }
    Ok(if remaining.is_some() {
        CoverageEncounter::Reached
    } else {
        CoverageEncounter::OutsideScope
    })
}

pub(crate) struct OpeningObservation {
    pub(crate) kind: &'static str,
    pub(crate) position: String,
    pub(crate) fen: String,
    pub(crate) anchor: String,
    pub(crate) actionable: bool,
    pub(crate) expected: Vec<String>,
    pub(crate) expected_san: Vec<String>,
    observed_ply: usize,
    move_number: u32,
    played_color: &'static str,
    pub(crate) played_san: String,
    pub(crate) ply: usize,
}

impl PatternBook {
    fn capture(
        db: &Connection,
        repertoire: &str,
        color: &str,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let mut book = Self::default();
        let complete = catalog::visit_authored_routes(db, repertoire, color, stopped, |route| {
            book.add_route(route, 0, stopped)
        })?;
        ensure!(complete, Unavailable);
        Ok(book)
    }

    pub(crate) fn capture_for_patterns(
        db: &Connection,
        repertoire: &str,
        color: &str,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let mut book = Self::default();
        let complete = catalog::visit_game_pattern_routes(
            db,
            repertoire,
            color,
            stopped,
            |route, start_at| book.add_route(route, start_at, stopped),
        )?;
        ensure!(complete, Unavailable);
        Ok(book)
    }

    fn add_route(
        &mut self,
        route: chess::Route,
        start_at: usize,
        stopped: &dyn Fn() -> bool,
    ) -> Result<()> {
        let root = chess::position_id(&chess::position(&route.fen)?);
        let mut node = *self.roots.entry(root).or_insert_with(|| {
            self.nodes.push(PatternNode::default());
            self.nodes.len() - 1
        });
        for (ply, movement) in route.moves.into_iter().enumerate() {
            ensure!(!stopped(), Unavailable);
            self.nodes[node].authored_continuation |= ply >= start_at;
            if let Some(&existing) = self.nodes[node].edges.get(&movement) {
                node = existing;
            } else {
                let next = self.nodes.len();
                self.nodes.push(PatternNode::default());
                self.nodes[node].edges.insert(movement, next);
                node = next;
            }
        }
        Ok(())
    }

    pub(crate) fn observe(
        &self,
        game: &crate::game_ir::Mainline,
        learner: Color,
        stopped: &dyn Fn() -> bool,
    ) -> Result<BookOutcome> {
        let mut board = chess::position(game.start())?;
        let Some(&root) = self.roots.get(&chess::position_id(&board)) else {
            return Ok(BookOutcome::Unmatched);
        };
        let mut node = root;
        let mut moves = game.moves().enumerate();
        while let Some((ply, played)) = moves.next() {
            ensure!(!stopped(), Unavailable);
            let matched = &self.nodes[node];
            let edges = &matched.edges;
            if let Some(&next) = edges.get(&played) {
                node = next;
                board.play_unchecked(chess::parse_move(&board, &played)?);
                continue;
            }
            let movement = chess::parse_move(&board, &played)?;
            let observing_opponent = board.turn() != learner;
            let position = chess::position_id(&board);
            let played_san = SanPlus::from_move(board.clone(), movement).to_string();
            let played_color = chess::color_name(board.turn());
            let move_number = board.fullmoves().get();
            let kind = if edges.is_empty() {
                "extension"
            } else if observing_opponent {
                "gap"
            } else {
                "miss"
            };
            let mut expected: Vec<_> = edges.keys().cloned().collect();
            expected.sort();
            let expected_san = expected
                .iter()
                .map(|uci| {
                    let movement = chess::parse_move(&board, uci)?;
                    Ok(SanPlus::from_move(board.clone(), movement).to_string())
                })
                .collect::<Result<Vec<_>>>()?;
            if observing_opponent {
                board.play_unchecked(movement);
                if kind == "extension" && moves.next().is_none() {
                    return Ok(BookOutcome::Followed);
                }
            }
            let anchor = chess::position_id(&board);
            let position = if kind == "extension" {
                anchor.clone()
            } else {
                position
            };
            return Ok(BookOutcome::Observed(OpeningObservation {
                kind,
                position,
                fen: chess::fen(&board),
                anchor,
                expected,
                expected_san,
                played_san,
                observed_ply: ply,
                move_number,
                played_color,
                ply: ply + usize::from(observing_opponent),
                actionable: (kind == "extension" || matched.authored_continuation)
                    && (kind != "miss" || edges.len() == 1)
                    && !board.legal_moves().is_empty(),
            }));
        }
        Ok(BookOutcome::Followed)
    }
}
