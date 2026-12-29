//! Material minimax restricted to legal captures on one square.
use super::{limit::Limit, uci, value};
use pgn_reader::shakmaty::{Chess, Color, Move, Position, Role, Square};
use std::time::Instant;

pub(crate) const MAX_PLIES: usize = 12;
pub(crate) const MAX_NODES: usize = 10_000;

pub(crate) struct Budget<L = Instant> {
    pub plies: usize,
    pub remaining: usize,
    pub deadline: L,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Result {
    Settled { gain: i16, moves: Vec<String> },
    Unresolved,
    Terminal,
}

struct Search {
    learner: Color,
    target: Square,
    baseline: i16,
}

struct Witness {
    gain: i16,
    moves: Vec<String>,
    terminal: bool,
}

pub(crate) fn evaluate(board: &Chess, capture: Move, budget: &mut Budget<impl Limit>) -> Result {
    if !capture.is_capture() || !board.is_legal(capture) || budget.plies == 0 {
        return Result::Unresolved;
    }
    let search = Search {
        learner: board.turn(),
        target: capture.to(),
        baseline: balance(board, board.turn()),
    };
    let mut after = board.clone();
    after.play_unchecked(capture);
    match search.visit(&after, 1, budget) {
        Ok(witness) if witness.terminal => Result::Terminal,
        Ok(mut witness) => {
            witness.moves.reverse();
            witness.moves.insert(0, uci(capture));
            Result::Settled {
                gain: witness.gain,
                moves: witness.moves,
            }
        }
        Err(result) => result,
    }
}

pub(crate) fn balance(board: &Chess, learner: Color) -> i16 {
    let side = |color| -> i16 {
        Role::ALL
            .into_iter()
            .map(|role| {
                i16::from(value(role)) * (board.board().by_piece(role.of(color)).count() as i16)
            })
            .sum()
    };
    side(learner) - side(!learner)
}

impl Search {
    fn visit(
        &self,
        board: &Chess,
        ply: usize,
        budget: &mut Budget<impl Limit>,
    ) -> std::result::Result<Witness, Result> {
        if budget.remaining == 0 || !budget.deadline.visit() {
            return Err(Result::Unresolved);
        }
        budget.remaining -= 1;
        let mut replies = board.legal_moves();
        let terminal = replies.is_empty() || board.is_insufficient_material();
        let stop = || Witness {
            gain: balance(board, self.learner) - self.baseline,
            moves: Vec::new(),
            terminal,
        };
        if terminal {
            return Ok(stop());
        }
        let checked = board.is_check();
        let count = replies.len();
        replies.retain(|reply| reply.is_capture() && reply.to() == self.target);
        if checked && replies.len() != count || ply >= budget.plies && !replies.is_empty() {
            return Err(Result::Unresolved);
        }
        replies.sort_unstable_by_key(|&reply| uci(reply));
        let mut best = (!checked && replies.len() < count).then(stop);
        let learner_turn = board.turn() == self.learner;
        for reply in replies {
            let mut next = board.clone();
            next.play_unchecked(reply);
            let mut witness = self.visit(&next, ply + 1, budget)?;
            witness.moves.push(uci(reply));
            if best.as_ref().is_none_or(|previous| {
                if learner_turn {
                    (witness.gain, std::cmp::Reverse(witness.moves.len()))
                        > (previous.gain, std::cmp::Reverse(previous.moves.len()))
                } else {
                    (std::cmp::Reverse(witness.gain), witness.moves.len())
                        > (std::cmp::Reverse(previous.gain), previous.moves.len())
                }
            }) {
                best = Some(witness);
            }
        }
        best.ok_or(Result::Unresolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chess::{parse_move, position};
    use std::time::Duration;

    fn budget() -> Budget {
        Budget {
            plies: MAX_PLIES,
            remaining: MAX_NODES,
            deadline: Instant::now() + Duration::from_secs(1),
        }
    }

    #[test]
    fn legal_exchange_orders_and_control_positions() -> anyhow::Result<()> {
        let positions = [
            ("6k1/8/4p3/3r4/5N2/8/8/6K1 w - - 0 1", "f4d5", 2),
            ("6k1/8/4p3/3q4/8/8/8/3R2K1 w - - 0 1", "d1d5", 4),
            ("6k1/8/4pn2/3b4/4PN2/8/8/3R2K1 w - - 0 1", "e4d5", 3),
            ("6k1/8/4pn2/3b4/4PN2/8/8/3R2K1 w - - 0 1", "f4d5", 1),
            ("6k1/8/4pn2/3b4/4PN2/8/8/3R2K1 w - - 0 1", "d1d5", -1),
            ("7k/8/4pn2/R2p4/8/8/6B1/3Q2K1 w - - 0 1", "g2d5", -2),
            ("7k/8/4pn2/R2p4/8/8/6B1/3Q2K1 w - - 0 1", "a5d5", -3),
            ("7k/8/4pn2/R2p4/8/8/6B1/3Q2K1 w - - 0 1", "d1d5", -7),
            ("4k3/p7/8/3r4/5N2/8/8/6K1 w - - 0 1", "f4d5", 5),
            ("4k3/8/4p3/3r4/5N2/8/8/4R1K1 w - - 0 1", "f4d5", 5),
            ("7k/p7/4pn2/3b4/4PN2/5B2/8/6K1 w - - 0 1", "e4d5", 3),
        ];
        for (fen, root, expected) in positions {
            let board = position(fen)?;
            let result = evaluate(&board, parse_move(&board, root)?, &mut budget());
            let Result::Settled { gain, moves } = result else {
                anyhow::bail!("{fen} {root}: {result:?}");
            };
            assert_eq!(gain, expected, "{fen} {root} {moves:?}");
            let mut after = board.clone();
            for movement in moves {
                after.play_unchecked(parse_move(&after, &movement)?);
            }
            assert_eq!(
                balance(&after, board.turn()) - balance(&board, board.turn()),
                gain
            );
        }
        Ok(())
    }

    #[test]
    fn special_capture_deltas_and_check_evasions() -> anyhow::Result<()> {
        for (fen, movement, gain) in [
            ("7k/8/8/3pP3/8/p7/8/7K w - d6 0 40", "e5d6", 1),
            ("7r/k5P1/8/8/8/1r6/8/7K w - - 0 1", "g7h8n", 7),
        ] {
            let board = position(fen)?;
            assert!(matches!(
                evaluate(&board, parse_move(&board, movement)?, &mut budget()),
                Result::Settled { gain: actual, .. } if actual == gain
            ));
        }
        let board = position("6k1/8/4p3/3r4/4P3/8/8/6K1 w - - 0 1")?;
        assert!(matches!(
            evaluate(&board, parse_move(&board, "e4d5")?, &mut budget()),
            Result::Settled { gain: 4, .. }
        ));
        let drawn = position("4k3/8/8/3r4/5N2/8/8/6K1 w - - 0 1")?;
        assert_eq!(
            evaluate(&drawn, parse_move(&drawn, "f4d5")?, &mut budget()),
            Result::Terminal
        );
        let checked = position("4k3/8/4p3/3r4/2B5/8/8/4R1K1 w - - 0 1")?;
        assert_eq!(
            evaluate(&checked, parse_move(&checked, "c4d5")?, &mut budget()),
            Result::Settled {
                gain: 5,
                moves: vec!["c4d5".into()]
            }
        );
        let checked = position("3k4/8/4p3/3r4/5N2/8/8/3R2K1 w - - 0 1")?;
        assert_eq!(
            evaluate(&checked, parse_move(&checked, "d1d5")?, &mut budget()),
            Result::Unresolved
        );
        Ok(())
    }

    #[test]
    fn a_forced_recapture_cannot_be_declined_out_of_check() -> anyhow::Result<()> {
        let board = position("b6k/1np2B2/P1P3K1/8/8/8/8/8 w - - 0 1")?;
        let root = parse_move(&board, "a6b7")?;
        assert_eq!(
            evaluate(&board, root, &mut budget()),
            Result::Settled { gain: 5, moves: ["a6b7", "a8b7", "c6b7"].map(str::to_owned).to_vec() }
        );
        Ok(())
    }

    #[test]
    fn incomplete_search_cannot_confirm_a_capture() -> anyhow::Result<()> {
        let board = position("6k1/8/4p3/3r4/5N2/8/8/6K1 w - - 0 1")?;
        let root = parse_move(&board, "f4d5")?;
        assert_eq!(
            evaluate(
                &board,
                root,
                &mut Budget {
                    plies: 1,
                    ..budget()
                }
            ),
            Result::Unresolved
        );
        assert_eq!(
            evaluate(
                &board,
                root,
                &mut Budget {
                    remaining: 1,
                    ..budget()
                }
            ),
            Result::Unresolved
        );
        Ok(())
    }
}
