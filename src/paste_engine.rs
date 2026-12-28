//! Disposable analysis of a single decision. No game, Study or catalog access.
use crate::{chess, opening_engine, tactic_worker_protocol as wire};
use pgn_reader::shakmaty::{Chess, Color, Position};
use serde_json::{Value, json};
use tokio::time::{Duration, Instant};

struct Input {
    fen: String,
    moves: Vec<String>,
    played: String,
    depth: u8,
}

impl Input {
    fn budget(&self) -> Option<Duration> {
        let millis = match self.depth {
            12 => wire::PREVIEW_MILLIS,
            20 => wire::CONFIRM_MILLIS,
            _ => return None,
        };
        Some(Duration::from_millis(millis.into()))
    }
}

fn position(input: &Input) -> Option<Chess> {
    if input.moves.len() >= chess::MAX_PLIES || input.budget().is_none() {
        return None;
    }
    let mut board = chess::strict_position(&input.fen).ok()?;
    for movement in &input.moves {
        let play = chess::parse_move(&board, movement).ok()?;
        if chess::uci(play) != *movement {
            return None;
        }
        board.play_unchecked(play);
    }
    chess::legal(&board)
        .contains(&input.played)
        .then_some(board)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StageError {
    Busy,
    Unavailable,
    Failed,
    Invalid,
}

/// A stage owns its admission, validation, IPC and comparison deadline.
/// The review runner owns all retries, ordering and persisted progress.
pub(crate) async fn evaluate_stage(
    endpoint: Option<&opening_engine::ReviewEndpoint>,
    fen: String,
    moves: Vec<String>,
    played: String,
    depth: u8,
) -> Result<Value, StageError> {
    let start = Instant::now();
    let input = Input {
        fen,
        moves,
        played,
        depth,
    };
    let deadline = start + input.budget().ok_or(StageError::Invalid)?;
    evaluate_before(endpoint, input, deadline, Instant::now).await
}

async fn evaluate_before(
    endpoint: Option<&opening_engine::ReviewEndpoint>,
    input: Input,
    deadline: Instant,
    mut now: impl FnMut() -> Instant,
) -> Result<Value, StageError> {
    if now() >= deadline {
        return Err(StageError::Failed);
    }
    let result = match position(&input) {
        Some(board) => evaluate(endpoint, input, board, deadline).await,
        None => Err(StageError::Invalid),
    };
    if now() >= deadline {
        Err(StageError::Failed)
    } else {
        result
    }
}

async fn evaluate(
    endpoint: Option<&opening_engine::ReviewEndpoint>,
    input: Input,
    board: Chess,
    deadline: Instant,
) -> Result<Value, StageError> {
    let history = wire::PositionHistory {
        start: input.fen,
        moves: input.moves,
    };
    let result =
        opening_engine::history_roots(endpoint, chess::fen(&board), history, input.depth, deadline)
            .await;
    use wire::SparRootsReply as Reply;
    match result {
        Reply::Busy {} => Err(StageError::Busy),
        Reply::Unavailable {} => Err(StageError::Unavailable),
        Reply::Invalid {} => Err(StageError::Invalid),
        Reply::Evaluated {
            engine,
            depth,
            lines,
        } if depth == input.depth && (1..=128).contains(&engine.len()) => {
            let roots = lines
                .into_iter()
                .map(|line| wire::Root {
                    first_move: line.first_move,
                    score: line.score,
                })
                .collect();
            compare(&board, &input.played, roots).ok_or(StageError::Failed)
        }
        _ => Err(StageError::Failed),
    }
}

fn compare(board: &Chess, played: &str, roots: Vec<wire::Root>) -> Option<Value> {
    let roots = opening_engine::rank_roots(board, roots).ok()?;
    let side = if board.turn() == Color::White {
        wire::Side::White
    } else {
        wire::Side::Black
    };
    let best = roots.first()?;
    let (outcome, score) = best.score.order(side);
    let played_score = roots.iter().find(|r| r.first_move == played)?.score;
    let (actual, value) = played_score.order(side);
    let loss = (outcome == 0 && actual == 0).then_some(score - value);
    let mate = match (outcome, actual) {
        (1, 0 | -1) => Some("missed"),
        (0, -1) => Some("allowed"),
        _ => None,
    };
    Some(json!({
        "best":best.first_move, "loss":loss, "mate":mate,
        "bestScore":best.score, "playedScore":played_score, "secondScore":roots.get(1).map(|r|r.score)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire::{Score::*, Side::*};

    #[test]
    fn every_root_and_side_are_required_before_comparing() {
        let mut board = Chess::default();
        for (best, played, sign) in [("e2e4", "d2d4", 1), ("e7e5", "d7d5", -1)] {
            let side = if sign == 1 { White } else { Black };
            let other = if sign == 1 { Black } else { White };
            let cp = |n| Centipawns { white: n * sign };
            let score = |a, b| {
                let mut roots: Vec<_> = chess::legal(&board)
                    .into_iter()
                    .map(|m| wire::Root {
                        score: if m == best {
                            a
                        } else if m == played {
                            b
                        } else {
                            Mate {
                                winner: other,
                                moves: 1,
                            }
                        },
                        first_move: m,
                    })
                    .collect();
                let result = compare(&board, played, roots.clone()).unwrap();
                roots.pop();
                assert!(compare(&board, played, roots).is_none());
                result
            };
            for diff in [99, 100] {
                assert_eq!(
                    score(cp(50), cp(50 - diff)),
                    json!({"best":best,"loss":diff,"mate":null,
                            "bestScore":cp(50),"playedScore":cp(50-diff),"secondScore":cp(50-diff)})
                );
            }
            let won = Mate {
                winner: side,
                moves: 2,
            };
            assert_eq!(score(won, cp(50))["mate"], "missed");
            assert_eq!(
                score(
                    cp(-50),
                    Mate {
                        winner: other,
                        moves: 4
                    }
                )["mate"],
                "allowed"
            );
            assert_eq!(
                score(
                    won,
                    Mate {
                        winner: side,
                        moves: 4
                    }
                ),
                json!({"best":best,"loss":null,"mate":null,"bestScore":won,
                    "playedScore":Mate{winner:side,moves:4}, "secondScore":Mate{winner:side,moves:4}})
            );
            board.play_unchecked(chess::parse_move(&board, best).unwrap());
        }
    }

    #[tokio::test]
    async fn long_legal_history_reaches_the_exact_turn() {
        let mut input = Input {
            fen: chess::fen(&Chess::default()),
            moves: ["g1f3", "g8f6", "f3g1", "f6g8"]
                .into_iter()
                .cycle()
                .take(160)
                .map(String::from)
                .collect(),
            played: "e2e4".into(),
            depth: 20,
        };
        assert_eq!(position(&input).unwrap().fullmoves().get(), 81);
        input.moves.pop();
        assert!(position(&input).is_none());
        let start = Instant::now();
        let deadline = start + input.budget().unwrap();
        let invalid = Input {
            moves: input.moves.clone(),
            fen: input.fen.clone(),
            played: input.played.clone(),
            depth: input.depth,
        };
        let timely = evaluate_before(None, invalid, deadline, Instant::now).await;
        assert_eq!(timely, Err(StageError::Invalid));
        // The same illegal last ply crosses its deadline during validation.
        let mut clock = [start, deadline].into_iter();
        let late =
            evaluate_before(None, input, deadline, || clock.next().unwrap_or(deadline)).await;
        assert_eq!(late, Err(StageError::Failed));
    }
}
